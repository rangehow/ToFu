//! Wave 4 pure-Rust domain ops — Handlers Batch B:
//! `search/_core.py`, `search/_handlers.py`, `search/_presentation.py`,
//! `tool_result_artifacts.py`, `code_exec.py`, `poll.py`, `memory.py`,
//! `_background_command.py`, `browser.py`, `paper_build.py`, `skills.py`,
//! `misc/_agents.py`, `_mcp_local_paths.py`, `paper_citations.py`,
//! `paper_quality.py`, and `_mcp_files.py`.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::{json, Map, Value};
use url::Url;

use crate::error::{RpcError, RpcResult};
use crate::handlers::{artifacts, gates, gateway_project, presenters, search_ops};
use crate::llm_fallback::canonical_json_string;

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
        Some(Value::Number(n)) => n
            .as_i64()
            .map_or_else(|| n.as_f64().is_some_and(|f| f != 0.0), |i| i != 0),
        Some(Value::String(st)) => !st.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn as_i64(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::Bool(b)) => Some(i64::from(*b)),
        Some(Value::String(st)) => st.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn as_usize(v: Option<&Value>) -> Option<usize> {
    as_i64(v).and_then(|i| usize::try_from(i).ok())
}

fn as_f64(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        Some(Value::String(st)) => st.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn fmt_commas_usize(n: usize) -> String {
    let digits = n.to_string();
    let bytes = digits.as_bytes();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, b) in bytes.iter().enumerate() {
        #[allow(clippy::manual_is_multiple_of)]
        if i > 0 && (bytes.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(*b as char);
    }
    out
}

fn py_repr_str(text: &str) -> String {
    let has_single = text.contains('\'');
    let has_double = text.contains('"');
    let quote = if has_single && !has_double { '"' } else { '\'' };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn parse_url_scheme_and_host(raw: &str) -> (String, String) {
    let trimmed = raw.trim();
    if let Ok(parsed) = Url::parse(trimmed) {
        let scheme = parsed.scheme().to_ascii_lowercase();
        let host = parsed.host_str().unwrap_or("").to_string();
        return (scheme, host);
    }
    if let Some((prefix, _)) = trimmed.split_once(':') {
        let valid_scheme = !prefix.is_empty()
            && prefix
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic())
            && prefix
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        if valid_scheme {
            return (prefix.to_ascii_lowercase(), String::new());
        }
    }
    (String::new(), String::new())
}

fn ct_eq_hex(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn first_line(text: &str) -> &str {
    text.split('\n').next().unwrap_or("")
}

// ── 1. handlers/search/_core.py ─────────────────────────────────────────────

fn build_download_failure(code: &str, message: &str, retryable: bool, next_action: &str) -> Value {
    let clean_code = if code.is_empty() {
        "server_download_failed"
    } else {
        code
    };
    let clean_msg = if message.is_empty() {
        "The URL could not be downloaded."
    } else {
        message
    };
    let clean_action: String = next_action
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(300)
        .collect();
    json!({
        "location": Value::Null,
        "saved_path": Value::Null,
        "is_asset": false,
        "error_code": truncate_chars(clean_code, 96),
        "error_msg": truncate_chars(clean_msg, 500),
        "retryable": retryable,
        "next_action": clean_action,
    })
}

pub fn build_download_outcome(payload: &Value) -> Value {
    let kind = s(payload.get("kind"));
    match kind.as_str() {
        "failure" => build_download_failure(
            &s(payload.get("code")),
            &s(payload.get("message")),
            truthy(payload.get("retryable")),
            &s(payload.get("next_action")),
        ),
        "invalid_url" => build_download_failure(
            "server_download_invalid_url",
            "browser_download_url_to_server requires an http:// or https:// URL.",
            false,
            "Use read_files for a local path; otherwise provide the exact remote URL.",
        ),
        "too_large" => build_download_failure(
            "server_download_too_large",
            "The remote response exceeds the 500 MiB file download limit.",
            false,
            "Stop: this file exceeds the supported 500 MiB download ceiling.",
        ),
        "direct_staging_error" => {
            let raw_code = s(payload.get("code"));
            let code = if raw_code.is_empty() {
                "server_download_staging_failed"
            } else {
                raw_code.as_str()
            };
            let retryable = matches!(
                code,
                "server_download_disk_headroom"
                    | "server_download_staging_capacity"
                    | "server_download_storage_error"
            );
            let detail = s(payload.get("detail"));
            let message = if detail.is_empty() {
                "The response was fetched but could not be committed to server staging."
            } else {
                detail.as_str()
            };
            let next_action = if retryable {
                "Retry once; if it repeats, report a server staging capacity/storage failure."
            } else {
                "Report the server staging rejection."
            };
            build_download_failure(code, message, retryable, next_action)
        }
        "direct_ok" => {
            let receipt = payload.get("receipt").unwrap_or(&Value::Null);
            let fallback_ct = s(payload.get("content_type"));
            let ct = {
                let rct = s(receipt.get("contentType"));
                if !rct.is_empty() {
                    rct
                } else {
                    fallback_ct
                }
            };
            json!({
                "location": "server_staging",
                "saved_path": receipt.get("path").cloned().unwrap_or(Value::Null),
                "is_asset": true,
                "transport": "server_direct",
                "content_type": ct,
                "size_bytes": as_i64(receipt.get("sizeBytes")).unwrap_or(0),
                "sha256": s(receipt.get("sha256")),
                "error_code": Value::Null,
                "error_msg": Value::Null,
            })
        }
        "browser_invalid_receipt" => build_download_failure(
            "browser_file_transfer_invalid_receipt",
            "The browser transfer completed without a valid server staging receipt.",
            true,
            "Retry the exact download once; report a transfer integrity failure if it repeats.",
        ),
        "browser_html_response" => build_download_failure(
            "download_response_not_file",
            "The selected browser received an HTML/login page instead of the requested file.",
            true,
            "Open and finish login for this site in the selected browser, then retry browser_download_url_to_server with the same URL.",
        ),
        "browser_ok" => {
            let receipt = payload.get("receipt").unwrap_or(&Value::Null);
            let destination = s(payload.get("destination"));
            json!({
                "location": "server_staging",
                "saved_path": destination,
                "is_asset": true,
                "transport": "browser_authenticated",
                "content_type": s(receipt.get("contentType")),
                "size_bytes": as_i64(receipt.get("sizeBytes")).unwrap_or(0),
                "sha256": s(receipt.get("sha256")),
                "transfer_id": s(receipt.get("transferId")),
                "error_code": Value::Null,
                "error_msg": Value::Null,
            })
        }
        "exception" => {
            let classified = search_ops::classify_download_exception(
                &s(payload.get("exc_kind")),
                &s(payload.get("exc_code")),
                &s(payload.get("detail")),
                &s(payload.get("direct_error")),
                &s(payload.get("withheld_action")),
            );
            build_download_failure(
                &s(classified.get("code")),
                &s(classified.get("message")),
                truthy(classified.get("retryable")),
                &s(classified.get("next_action")),
            )
        }
        _ => build_download_failure("", "", false, ""),
    }
}

pub fn check_fetch_url_scheme(payload: &Value) -> Value {
    let target_url = s(payload.get("target_url"));
    let (scheme, _host) = parse_url_scheme_and_host(&target_url);
    if !scheme.is_empty() && scheme != "http" && scheme != "https" {
        return json!({
            "allowed": false,
            "scheme": scheme,
            "result": {
                "url": target_url,
                "page_content": Value::Null,
                "is_pdf": false,
                "raw_chars": 0,
                "filtered_chars": 0,
                "error_msg": format!("Rejected: {scheme}:// scheme (use read_files for local paths)"),
                "saved_path": Value::Null,
                "is_asset": false,
                "reason": "rejected",
            },
        });
    }
    json!({"allowed": true, "scheme": scheme})
}

pub fn classify_fetch_url_outcome(payload: &Value) -> Value {
    let target_url = s(payload.get("target_url"));
    let page_content_opt = payload
        .get("page_content")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
        .map(ToOwned::to_owned);
    let fetched_source_opt = payload
        .get("fetched_source")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
        .map(ToOwned::to_owned);
    let diag = payload.get("fetch_diag").unwrap_or(&Value::Null);
    let irrelevant = truthy(payload.get("irrelevant"));
    let withheld = s(payload.get("withheld_notice"));
    let browser_body_log = s(payload.get("browser_body_log"));
    let retry_after_log = s(payload.get("retry_after_log"));
    let retry_after_action = s(payload.get("retry_after_action"));
    let asset = payload.get("asset").and_then(Value::as_object);

    let is_pdf = target_url
        .to_ascii_lowercase()
        .trim_end_matches('/')
        .ends_with(".pdf")
        || fetched_source_opt
            .as_deref()
            .or(page_content_opt.as_deref())
            .is_some_and(|c| c.starts_with("[Page "));
    let mut raw_chars = as_usize(payload.get("raw_chars")).unwrap_or_else(|| {
        fetched_source_opt
            .as_ref()
            .or(page_content_opt.as_ref())
            .map(|c| c.chars().count())
            .unwrap_or(0)
    });

    if truthy(payload.get("check_soft_block")) {
        if let Some(pc) = page_content_opt.as_deref() {
            if search_ops::looks_soft_blocked(pc) {
                let sb = search_ops::build_fetch_soft_block_result(&target_url, is_pdf, raw_chars);
                return json!({
                    "soft_blocked": true,
                    "host": sb.get("host").cloned().unwrap_or(Value::Null),
                    "result": sb.get("result").cloned().unwrap_or(Value::Null),
                });
            }
        }
    }

    let mut page_content = page_content_opt;
    let mut saved_path = Value::Null;
    let mut asset_location = Value::Null;
    let mut asset_transport = Value::Null;
    let mut asset_sha256 = Value::Null;
    let mut error_msg: Option<String> = None;
    let mut http_failure: Option<Map<String, Value>> = None;
    let mut is_asset = false;
    let mut drop_images = false;
    let browser_status_unknown = truthy(diag.get("browser_status_unknown"));
    let mut reason = if page_content.is_some() {
        "extracted_ok".to_string()
    } else {
        "fetch_failed".to_string()
    };

    let http_status_strict_int = diag
        .get("http_status")
        .filter(|v| !v.is_boolean())
        .and_then(Value::as_i64)
        .filter(|&code| (400..=599).contains(&code));

    if irrelevant {
        reason = "irrelevant".to_string();
        error_msg = Some(
            "Fetched successfully, but the content filter judged this page \
             irrelevant to the query. The page was readable — re-fetching it \
             will not change the verdict; refine the query or try another source."
                .to_string(),
        );
    } else if page_content.is_none() && http_status_strict_int.is_some() {
        drop_images = true;
        let status = http_status_strict_int.unwrap();
        let mut detail = {
            let d = s(diag.get("detail"));
            if d.is_empty() {
                format!("Server returned HTTP {status}.")
            } else {
                d
            }
        };
        if truthy(diag.get("browser_body")) && !browser_body_log.is_empty() {
            detail = format!("{detail} Browser response body: {browser_body_log}");
        }
        let retry_after = diag.get("retry_after").cloned().unwrap_or(Value::Null);
        if !retry_after.is_null() {
            let ra_disp = if !retry_after_log.is_empty() {
                retry_after_log
            } else {
                truncate_chars(&s(Some(&retry_after)), 64)
            };
            detail = format!("{detail} Retry-After: {ra_disp}");
        }
        let mut hf = Map::new();
        hf.insert("status".to_string(), json!(status));
        hf.insert("retry_after".to_string(), retry_after.clone());
        hf.insert("detail".to_string(), Value::String(detail.clone()));
        http_failure = Some(hf);
        reason = format!("fetch_failed:http_{status}");
        let msg = if !retry_after.is_null() && !retry_after_action.is_empty() {
            format!("{detail} {retry_after_action}")
        } else {
            detail
        };
        error_msg = Some(msg);
    } else if page_content.is_none()
        && diag.get("reason").and_then(Value::as_str) == Some("skip_domain")
    {
        reason = "rejected".to_string();
        error_msg = diag
            .get("detail")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
    } else if page_content.is_none() {
        drop_images = true;
        if let Some(a) = asset {
            page_content = a
                .get("page_content")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            if let Some(rc) = as_usize(a.get("raw_chars")) {
                raw_chars = rc;
            }
            saved_path = a.get("saved_path").cloned().unwrap_or(Value::Null);
            is_asset = truthy(a.get("is_asset"));
            asset_location = a.get("location").cloned().unwrap_or(Value::Null);
            asset_transport = a.get("transport").cloned().unwrap_or(Value::Null);
            asset_sha256 = a.get("sha256").cloned().unwrap_or(Value::Null);
            reason = "asset".to_string();
        } else {
            let diag_reason = s(diag.get("reason"));
            if !diag_reason.is_empty() {
                reason = format!("fetch_failed:{diag_reason}");
            }
            let diag_detail = s(diag.get("detail"));
            if !diag_detail.is_empty() {
                error_msg = Some(diag_detail);
            }
        }
    }

    if !withheld.is_empty() && page_content.is_none() && !irrelevant {
        error_msg = Some(match error_msg {
            Some(existing) if !existing.is_empty() => format!("{existing} {withheld}"),
            _ => withheld.clone(),
        });
        if let Some(ref mut hf) = http_failure {
            let d = s(hf.get("detail"));
            hf.insert(
                "detail".to_string(),
                Value::String(format!("{d} {withheld}")),
            );
        }
    }

    let filtered_chars = page_content
        .as_ref()
        .map(|c| c.chars().count())
        .unwrap_or(0);
    let final_fetched_source = match (&fetched_source_opt, &page_content) {
        (Some(fs), Some(pc)) if fs != pc => Value::String(fs.clone()),
        (Some(fs), None) => Value::String(fs.clone()),
        _ if browser_status_unknown => page_content
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null),
        _ => Value::Null,
    };

    json!({
        "soft_blocked": false,
        "drop_images": drop_images,
        "result": {
            "url": target_url,
            "page_content": page_content.map(Value::String).unwrap_or(Value::Null),
            "is_pdf": is_pdf,
            "raw_chars": raw_chars,
            "filtered_chars": filtered_chars,
            "error_msg": error_msg.map(Value::String).unwrap_or(Value::Null),
            "saved_path": saved_path,
            "is_asset": is_asset,
            "reason": reason,
            "http_failure": http_failure.map(Value::Object).unwrap_or(Value::Null),
            "location": asset_location,
            "transport": asset_transport,
            "sha256": asset_sha256,
            "source_truncated": truthy(diag.get("truncated")),
            "browser_status_unknown": browser_status_unknown,
            "fetched_source": final_fetched_source,
        },
    })
}

pub fn prepare_web_search_options(payload: &Value) -> Value {
    let depth_raw = s(payload.get("depth")).trim().to_ascii_lowercase();
    let depth_mode = if depth_raw.is_empty() {
        "standard".to_string()
    } else {
        depth_raw
    };
    let vertical_raw = s(payload.get("vertical")).trim().to_ascii_lowercase();
    let vertical = if vertical_raw.is_empty() {
        "auto".to_string()
    } else {
        vertical_raw
    };
    let known_domains: HashSet<String> = payload
        .get("known_domains")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| s(Some(v)).to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();

    let vertical_mode = if vertical == "off" {
        "off"
    } else if vertical == "auto" {
        "auto"
    } else if known_domains.contains(&vertical) {
        "domain"
    } else {
        "unknown_auto"
    };

    let mut search_config = Map::new();
    if depth_mode == "scan" {
        search_config.insert("fetch_pages".to_string(), Value::Bool(false));
    } else if depth_mode == "deep" {
        search_config.insert("deepen".to_string(), Value::Bool(true));
    }

    json!({
        "depth_mode": depth_mode,
        "search_config": Value::Object(search_config),
        "vertical": vertical,
        "vertical_mode": vertical_mode,
    })
}

pub fn finalize_web_search_outcome(payload: &Value) -> Value {
    let failed_exc = s(payload.get("exception_message"));
    let has_results = truthy(payload.get("has_results"));
    let withheld = s(payload.get("withheld_notice"));

    let mut search_diag = if !failed_exc.is_empty() {
        Some(json!({
            "reason": "exception",
            "reason_detail": format!(
                "Search failed due to an internal error: {}",
                truncate_chars(&failed_exc, 200)
            ),
            "engine_errors": {},
            "engine_empty": [],
            "engine_ok": [],
        }))
    } else {
        payload
            .get("search_diag")
            .filter(|v| v.is_object())
            .cloned()
    };

    if !has_results && !withheld.is_empty() {
        let mut diag_map = search_diag
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        let prev = s(diag_map.get("reason_detail"));
        let joined = if prev.is_empty() {
            withheld
        } else {
            format!("{prev} {withheld}")
        };
        diag_map.insert("reason_detail".to_string(), Value::String(joined));
        search_diag = Some(Value::Object(diag_map));
    }

    json!({
        "search_diag": search_diag.unwrap_or(Value::Null),
    })
}

pub fn validate_browser_staging_receipt(payload: &Value) -> Value {
    let transfer_id = s(payload.get("transfer_id"));
    let transfer_short = truncate_chars(&transfer_id, 12);
    let candidate = s(payload.get("candidate"));
    let in_root = truthy(payload.get("in_root"));
    let basename = s(payload.get("basename"));
    let prefix = s(payload.get("prefix"));
    let is_file = truthy(payload.get("is_file"));

    if candidate.is_empty() || !in_root || !basename.starts_with(&prefix) || !is_file {
        return json!({
            "valid": false,
            "reason": "invalid_path",
            "should_delete": false,
            "transfer_short": transfer_short,
        });
    }

    let actual_size = as_i64(payload.get("actual_size")).unwrap_or(-1);
    let declared_size = as_i64(payload.get("declared_size")).unwrap_or(-2);
    if actual_size != declared_size {
        return json!({
            "valid": false,
            "reason": "size_mismatch",
            "should_delete": true,
            "transfer_short": transfer_short,
            "declared_size": declared_size,
            "actual_size": actual_size,
        });
    }

    let expected_sha = s(payload.get("expected_sha256"))
        .trim()
        .to_ascii_lowercase();
    let actual_sha = s(payload.get("actual_sha256")).trim().to_ascii_lowercase();
    let valid_hex = expected_sha.len() == 64
        && expected_sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !valid_hex || !ct_eq_hex(&expected_sha, &actual_sha) {
        return json!({
            "valid": false,
            "reason": "digest_mismatch",
            "should_delete": true,
            "transfer_short": transfer_short,
        });
    }

    json!({
        "valid": true,
        "reason": "ok",
        "should_delete": false,
        "transfer_short": transfer_short,
        "candidate": candidate,
    })
}

// ── 2. handlers/search/_handlers.py ─────────────────────────────────────────

pub fn assemble_web_search_result(payload: &Value) -> Value {
    let mode = s(payload.get("mode"));
    let rn = as_i64(payload.get("rn")).unwrap_or(0);

    if mode == "batch" {
        let query_list: Vec<String> = payload
            .get("query_list")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().map(|v| s(Some(v))).collect())
            .unwrap_or_default();
        let entries = payload
            .get("entries")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let mut all_display_results: Vec<Value> = Vec::new();
        let mut all_search_diags: Vec<Value> = Vec::new();
        let mut all_verticals: Vec<Value> = Vec::new();

        for entry in entries {
            let q = s(entry.get("query"));
            if let Some(diag) = entry.get("search_diag").and_then(Value::as_object) {
                if !diag.is_empty() {
                    let mut d = diag.clone();
                    d.insert("query".to_string(), Value::String(q.clone()));
                    all_search_diags.push(Value::Object(d));
                }
            }
            if let Some(drs) = entry.get("display_results").and_then(Value::as_array) {
                for dr in drs {
                    let mut row = dr.as_object().cloned().unwrap_or_default();
                    row.insert("_q".to_string(), Value::String(q.clone()));
                    all_display_results.push(Value::Object(row));
                }
            }
            if let Some(vp) = entry.get("vertical_payload").and_then(Value::as_object) {
                if !vp.is_empty() {
                    let mut v = vp.clone();
                    v.insert("query".to_string(), Value::String(q.clone()));
                    all_verticals.push(Value::Object(v));
                }
            }
        }

        let n = query_list.len();
        let mut round_updates = Map::new();
        round_updates.insert(
            "results".to_string(),
            Value::Array(all_display_results.clone()),
        );
        round_updates.insert("status".to_string(), Value::String("done".to_string()));
        round_updates.insert("_batchQueries".to_string(), json!(query_list));

        let mut event_payload = Map::new();
        event_payload.insert("type".to_string(), Value::String("tool_result".to_string()));
        event_payload.insert("roundNum".to_string(), json!(rn));
        event_payload.insert(
            "query".to_string(),
            Value::String(format!("🔍 {n} searches")),
        );
        event_payload.insert(
            "results".to_string(),
            Value::Array(all_display_results.clone()),
        );
        event_payload.insert("_batchQueries".to_string(), json!(query_list));
        event_payload.insert("status".to_string(), Value::String("done".to_string()));

        if !all_search_diags.is_empty() {
            let primary_diag = all_search_diags
                .iter()
                .find(|d| d.get("reason").and_then(Value::as_str) != Some("no_matches"))
                .unwrap_or(&all_search_diags[0])
                .clone();
            round_updates.insert(
                "searchDiags".to_string(),
                Value::Array(all_search_diags.clone()),
            );
            event_payload.insert("searchDiags".to_string(), Value::Array(all_search_diags));
            round_updates.insert("searchDiag".to_string(), primary_diag.clone());
            event_payload.insert("searchDiag".to_string(), primary_diag);
        }
        if all_display_results.is_empty() {
            round_updates.insert("_cacheableResult".to_string(), Value::Bool(false));
        }
        if !all_verticals.is_empty() {
            round_updates.insert("verticals".to_string(), Value::Array(all_verticals.clone()));
            event_payload.insert("verticals".to_string(), Value::Array(all_verticals));
        }

        return json!({
            "round_updates": Value::Object(round_updates),
            "event_payload": Value::Object(event_payload),
            "total_results": all_display_results.len(),
        });
    }

    // Single search mode
    let query = s(payload.get("query"));
    let display_results = payload
        .get("display_results")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total_fetched_chars: i64 = display_results
        .iter()
        .map(|r| as_i64(r.get("fetchedChars")).unwrap_or(0))
        .sum();

    let mut round_updates = Map::new();
    if display_results.is_empty() {
        round_updates.insert("_cacheableResult".to_string(), Value::Bool(false));
    }
    round_updates.insert("results".to_string(), Value::Array(display_results.clone()));
    round_updates.insert("status".to_string(), Value::String("done".to_string()));

    let mut event_payload = Map::new();
    event_payload.insert("type".to_string(), Value::String("tool_result".to_string()));
    event_payload.insert("roundNum".to_string(), json!(rn));
    event_payload.insert("query".to_string(), Value::String(query));
    event_payload.insert("results".to_string(), Value::Array(display_results.clone()));
    event_payload.insert("status".to_string(), Value::String("done".to_string()));

    if let Some(eb) = payload.get("engine_breakdown").filter(|v| truthy(Some(v))) {
        round_updates.insert("engineBreakdown".to_string(), eb.clone());
        event_payload.insert("engineBreakdown".to_string(), eb.clone());
    }
    if let Some(sd) = payload.get("search_diag").filter(|v| truthy(Some(v))) {
        round_updates.insert("searchDiag".to_string(), sd.clone());
        event_payload.insert("searchDiag".to_string(), sd.clone());
    }
    if let Some(vp) = payload.get("vertical_payload").filter(|v| truthy(Some(v))) {
        round_updates.insert("vertical".to_string(), vp.clone());
        event_payload.insert("vertical".to_string(), vp.clone());
    }

    json!({
        "round_updates": Value::Object(round_updates),
        "event_payload": Value::Object(event_payload),
        "total_results": display_results.len(),
        "total_fetched_chars": total_fetched_chars,
    })
}

const UNKNOWN_HTTP_STATUS_NOTE: &str =
    " [HTTP status unknown: the browser did not report the final \
document status; content is unverified.]";

pub fn format_fetch_url_content(payload: &Value) -> Value {
    let target_url = s(payload.get("target_url"));
    let mode = s(payload.get("mode"));
    let page_content = s(payload.get("page_content"));
    let filtered_chars =
        as_usize(payload.get("filtered_chars")).unwrap_or_else(|| page_content.chars().count());
    let error_msg = s(payload.get("error_msg"));
    let browser_status_unknown = truthy(payload.get("browser_status_unknown"));
    let source_truncated = truthy(payload.get("source_truncated"));
    let unknown_note = if browser_status_unknown {
        UNKNOWN_HTTP_STATUS_NOTE
    } else {
        ""
    };

    let mut producer_meta = payload
        .get("existing_producer_metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut set_producer_meta = false;
    if source_truncated {
        producer_meta.insert("truncated".to_string(), Value::Bool(true));
        set_producer_meta = true;
    }
    if browser_status_unknown {
        producer_meta.insert("browserHttpStatusUnknown".to_string(), Value::Bool(true));
        set_producer_meta = true;
    }

    let (tool_content, force_retain, extract_mode) = match mode.as_str() {
        "extract_ok" => {
            let extract_q = s(payload.get("extract_q"));
            let answer = s(payload.get("answer"));
            (
                format!("Extract from {target_url} — {extract_q}\n\n{answer}{unknown_note}"),
                true,
                true,
            )
        }
        "extract_error" => {
            let exc_text = s(payload.get("extract_error"));
            (
                format!(
                    "(extract mode unavailable: {exc_text} — raw content follows)\n\n\
                     Content from {target_url} ({} chars):\n\n{page_content}{unknown_note}",
                    fmt_commas_usize(filtered_chars)
                ),
                false,
                false,
            )
        }
        "focus" => {
            let focus_q = s(payload.get("focus_q"));
            let excerpt = s(payload.get("excerpt"));
            let raw_len = as_usize(payload.get("raw_len")).unwrap_or(filtered_chars);
            let exc_len = excerpt.chars().count();
            if exc_len < raw_len {
                producer_meta.insert("truncated".to_string(), Value::Bool(true));
                set_producer_meta = true;
            }
            (
                format!(
                    "Focused passages from {target_url} for \"{focus_q}\" ({} / {} chars):\n\n{excerpt}{unknown_note}",
                    fmt_commas_usize(exc_len),
                    fmt_commas_usize(raw_len)
                ),
                true,
                false,
            )
        }
        _ => {
            let text = if !page_content.is_empty() {
                format!(
                    "Content from {target_url} ({} chars):\n\n{page_content}{unknown_note}",
                    fmt_commas_usize(filtered_chars)
                )
            } else if !error_msg.is_empty() {
                format!("Failed to fetch {target_url}. ({error_msg})")
            } else {
                format!("Failed to fetch {target_url}.")
            };
            (text, false, false)
        }
    };

    json!({
        "tool_content": tool_content,
        "unknown_note": unknown_note,
        "cacheable": !page_content.is_empty(),
        "force_retain": force_retain,
        "extract_mode": extract_mode,
        "producer_metadata": if set_producer_meta { Value::Object(producer_meta) } else { Value::Null },
    })
}

pub fn assemble_fetch_batch_parts(payload: &Value) -> Value {
    let url_list: Vec<String> = payload
        .get("url_list")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|v| s(Some(v))).collect())
        .unwrap_or_default();
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut normalized_items: Vec<Value> = Vec::with_capacity(url_list.len());
    let mut parts: Vec<Value> = Vec::with_capacity(url_list.len());
    let mut source_truncated = false;
    let mut browser_unknown = false;
    let mut ok_count = 0usize;

    for (idx, target_url) in url_list.iter().enumerate() {
        let item = items
            .get(idx)
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| {
                json!({
                    "url": target_url,
                    "page_content": Value::Null,
                    "is_pdf": false,
                    "raw_chars": 0,
                    "filtered_chars": 0,
                    "error_msg": "internal fetch error (see logs)",
                })
            });
        source_truncated |= truthy(item.get("source_truncated"));
        let is_unknown = truthy(item.get("browser_status_unknown"));
        browser_unknown |= is_unknown;

        let pc = item
            .get("page_content")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty());
        if let Some(content) = pc {
            ok_count += 1;
            let filtered_chars =
                as_usize(item.get("filtered_chars")).unwrap_or_else(|| content.chars().count());
            let note = if is_unknown {
                UNKNOWN_HTTP_STATUS_NOTE
            } else {
                ""
            };
            parts.push(json!({
                "ok": true,
                "text": format!(
                    "Content from {target_url} ({} chars):\n\n{content}{note}",
                    fmt_commas_usize(filtered_chars)
                ),
            }));
        } else {
            parts.push(json!({
                "ok": false,
                "text": Value::Null,
            }));
        }
        normalized_items.push(item);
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

    json!({
        "items": normalized_items,
        "parts": parts,
        "source_truncated": source_truncated,
        "browser_unknown": browser_unknown,
        "producer_metadata": producer_metadata,
        "query_override": format!("📄 {} URLs", url_list.len()),
        "ok_count": ok_count,
    })
}

pub fn validate_and_format_server_download(payload: &Value) -> Value {
    let phase = s(payload.get("phase"));
    match phase.as_str() {
        "validate_url" => {
            let target_url = s(payload.get("target_url")).trim().to_string();
            let (scheme, hostname) = parse_url_scheme_and_host(&target_url);
            if (scheme != "http" && scheme != "https") || hostname.is_empty() {
                return json!({
                    "valid": false,
                    "error_spec": {
                        "code": "server_download_invalid_url",
                        "retryable": false,
                        "next_action": "Pass one complete http:// or https:// URL. Use read_files for a local path.",
                        "message": "browser_download_url_to_server requires a complete remote URL or a browser element target.",
                    },
                    "dr": {
                        "title": "Server download rejected",
                        "snippet": "A valid http(s) URL is required",
                        "url": "",
                        "source": "Server staging",
                        "fetched": false,
                        "fetchedChars": 0,
                        "badge": "invalid URL",
                    },
                    "query_override": "⬇ server download",
                });
            }
            json!({
                "valid": true,
                "url": target_url,
                "hostname": hostname,
            })
        }
        "element_error" => {
            let code = s(payload.get("code"));
            let message = s(payload.get("message"));
            json!({
                "error_spec": {
                    "code": code,
                    "retryable": truthy(payload.get("retryable")),
                    "next_action": s(payload.get("next_action")),
                    "message": message,
                },
                "dr": {
                    "title": "Browser download link unavailable",
                    "snippet": message,
                    "url": "",
                    "source": "Browser",
                    "fetched": false,
                    "fetchedChars": 0,
                    "badge": code,
                },
                "query_override": "⬇ browser link",
            })
        }
        _ => {
            // "format_result"
            let result = payload.get("result").unwrap_or(&Value::Null);
            let hostname = s(payload.get("hostname"));
            let err_code = s(result.get("error_code"));
            if !err_code.is_empty() {
                let err_msg = {
                    let m = s(result.get("error_msg"));
                    if m.is_empty() {
                        "The URL could not be downloaded.".to_string()
                    } else {
                        m
                    }
                };
                let snippet = {
                    let m = s(result.get("error_msg"));
                    if m.is_empty() {
                        err_code.clone()
                    } else {
                        m
                    }
                };
                return json!({
                    "ok": false,
                    "error_spec": {
                        "code": err_code,
                        "retryable": truthy(result.get("retryable")),
                        "next_action": s(result.get("next_action")),
                        "message": err_msg,
                    },
                    "dr": {
                        "title": "Server download failed",
                        "snippet": snippet,
                        "url": "",
                        "source": "Server staging",
                        "fetched": false,
                        "fetchedChars": 0,
                        "badge": err_code,
                    },
                    "query_override": format!("⬇ {hostname}"),
                });
            }
            let built = search_ops::build_download_receipt_payload(result, &hostname);
            json!({
                "ok": true,
                "dr": built.get("dr").cloned().unwrap_or(Value::Null),
                "query_override": built.get("query_override").cloned().unwrap_or(Value::Null),
                "tool_content": built.get("tool_content").cloned().unwrap_or(Value::Null),
            })
        }
    }
}

// ── 3. handlers/search/_presentation.py ─────────────────────────────────────

pub fn dedup_batch_result_bodies(payload: &Value) -> Value {
    let results = payload
        .get("results")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let query_index = as_i64(payload.get("query_index")).unwrap_or(1);
    let per_query_budget = as_usize(payload.get("per_query_budget")).unwrap_or(20_000);
    let canonical_keys = payload.get("canonical_keys").and_then(Value::as_array);
    let mut seen: HashMap<String, i64> = payload
        .get("seen_body_urls")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| as_i64(Some(v)).map(|i| (k.clone(), i)))
                .collect()
        })
        .unwrap_or_default();

    if results.is_empty() {
        return json!({"results": [], "seen_body_urls": seen});
    }

    let per_row_cap = (per_query_budget / results.len().max(1)).max(1);
    let mut projected: Vec<Value> = Vec::with_capacity(results.len());

    for (idx, row) in results.iter().enumerate() {
        let Some(robj) = row.as_object() else {
            projected.push(row.clone());
            continue;
        };
        let url = s(robj.get("url"));
        let body = s(robj.get("full_content"));
        let key = canonical_keys
            .and_then(|arr| arr.get(idx))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| url.trim().to_ascii_lowercase());
        if !key.is_empty() && !body.is_empty() && body.chars().count() <= per_row_cap {
            if let Some(&first_seen) = seen.get(&key) {
                if first_seen != query_index {
                    let mut copy_row = robj.clone();
                    copy_row.insert(
                        "full_content".to_string(),
                        Value::String(format!(
                            "[Same page body already shown in Search {first_seen} above]"
                        )),
                    );
                    projected.push(Value::Object(copy_row));
                    continue;
                }
            } else {
                seen.insert(key, query_index);
            }
        }
        projected.push(row.clone());
    }

    json!({
        "results": projected,
        "seen_body_urls": seen,
    })
}

pub fn retain_fetch_sources_plan(payload: &Value) -> Value {
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let force = truthy(payload.get("force"));

    let needs_retain = entries
        .iter()
        .any(|e| truthy(e.get("fetched_source")) || (force && truthy(e.get("page_content"))));
    if !needs_retain {
        return json!({"retain": false});
    }

    let mut originals: Vec<String> = Vec::with_capacity(entries.len());
    let mut any_truncated = false;
    let mut any_images = false;
    for e in entries {
        let url = s(e.get("url"));
        let fs = e
            .get("fetched_source")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty());
        let pc = if force {
            e.get("page_content")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
        } else {
            None
        };
        let original = fs.or(pc);
        if let Some(orig) = original {
            originals.push(format!(
                "Content from {url} ({} chars):\n\n{orig}",
                fmt_commas_usize(orig.chars().count())
            ));
        } else {
            originals.push(s(e.get("part")));
        }
        any_truncated |= truthy(e.get("source_truncated"));
        any_images |= truthy(e.get("has_images"));
    }

    json!({
        "retain": true,
        "canonical_text": originals.join("\n\n"),
        "source_coverage": if any_truncated { "partial" } else { "unknown" },
        "retention_coverage": if any_images { "partial" } else { "complete" },
    })
}

pub fn format_focused_fetch_passages(payload: &Value) -> Value {
    let target_url = s(payload.get("target_url"));
    let focus_query = s(payload.get("focus_query"));
    let excerpt = s(payload.get("excerpt"));
    let raw_len = as_usize(payload.get("raw_len"))
        .unwrap_or_else(|| s(payload.get("raw_source")).chars().count());
    let unknown_note = s(payload.get("unknown_note"));
    let excerpt_len = excerpt.chars().count();
    let trimmed = excerpt_len < raw_len;
    let text = format!(
        "Focused passages from {target_url} for \"{focus_query}\" ({} / {} chars):\n\n{excerpt}{unknown_note}",
        fmt_commas_usize(excerpt_len),
        fmt_commas_usize(raw_len)
    );
    json!({
        "text": text,
        "trimmed": trimmed,
    })
}

pub fn fetch_failure_text(payload: &Value) -> Value {
    let item = payload.get("item").unwrap_or(&Value::Null);
    let has_task = truthy(payload.get("has_task"));
    let url = s(item.get("url"));
    let mut message = format!("Failed to fetch {url}.");

    if has_task {
        if let Some(facts) = item.get("http_failure").and_then(Value::as_object) {
            if let Some(status) = facts
                .get("status")
                .filter(|v| !v.is_boolean())
                .and_then(Value::as_i64)
                .filter(|&c| (400..=599).contains(&c))
            {
                let detail = {
                    let d = s(facts.get("detail"));
                    if d.is_empty() {
                        format!("HTTP {status}")
                    } else {
                        d
                    }
                };
                return json!({
                    "kind": "http_failure",
                    "status": status,
                    "retry_after": facts.get("retry_after").cloned().unwrap_or(Value::Null),
                    "message": format!("{message} {detail}"),
                });
            }
        }
    }

    let err_msg = s(item.get("error_msg"));
    if !err_msg.is_empty() {
        message.push_str(&format!(" ({err_msg})"));
    }
    let execution_status = if item.get("reason").and_then(Value::as_str) == Some("irrelevant") {
        "ok"
    } else {
        "error"
    };
    json!({
        "kind": "plain",
        "message": message,
        "execution_status": execution_status,
    })
}

// ── 4. handlers/tool_result_artifacts.py ────────────────────────────────────

pub fn finalize_artifact_batch_wrapper(payload: &Value) -> Value {
    let mode = s(payload.get("mode"));
    let items: Vec<Value> = if mode == "index_raw" {
        payload
            .get("results")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .enumerate()
                    .map(|(index, result)| {
                        let mut obj = result.as_object().cloned().unwrap_or_else(|| {
                            let mut m = Map::new();
                            m.insert("status".to_string(), Value::String("error".to_string()));
                            m.insert(
                                "error".to_string(),
                                json!({"code": "artifact_store_unavailable", "retryable": true}),
                            );
                            m
                        });
                        obj.insert("index".to_string(), json!(index));
                        Value::Object(obj)
                    })
                    .collect()
            })
            .unwrap_or_default()
    } else {
        let mut fitted = payload
            .get("results")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if let Some(replacements) = payload.get("replacements").and_then(Value::as_array) {
            for entry in replacements {
                let Some(idx) = as_usize(entry.get("index")) else {
                    continue;
                };
                if idx >= fitted.len() {
                    continue;
                }
                if let Some(rep) = entry.get("replacement").filter(|v| v.is_object()) {
                    fitted[idx] = rep.clone();
                } else {
                    let item = &fitted[idx];
                    let mut fallback = Map::new();
                    for key in ["index", "artifactRef", "query"] {
                        if let Some(v) = item.get(key) {
                            fallback.insert(key.to_string(), v.clone());
                        }
                    }
                    fallback.insert("status".to_string(), Value::String("error".to_string()));
                    fallback.insert(
                        "error".to_string(),
                        json!({"code": "artifact_store_unavailable", "retryable": true}),
                    );
                    fitted[idx] = Value::Object(fallback);
                }
            }
        }
        fitted
    };

    let all_ok = items
        .iter()
        .all(|x| x.get("status").and_then(Value::as_str) == Some("ok"));
    let status = if all_ok { "ok" } else { "partial_failure" };
    let wrapper = json!({"status": status, "items": items});
    let serialized = canonical_json_string(&wrapper, true);
    json!({
        "wrapper": wrapper,
        "serialized": serialized,
        "succeeded": all_ok,
    })
}

pub fn compute_artifact_refit_limit(payload: &Value) -> Value {
    let fn_name = s(payload.get("fn_name"));
    let is_read = fn_name == "read_tool_artifact";
    let result = payload.get("result").unwrap_or(&Value::Null);
    let content = s(result.get("content"));

    if is_read && content.chars().count() <= 1 {
        return json!({"stop": true, "next_limit": 0});
    }

    let extent = if is_read {
        content.len() as i64
    } else {
        result
            .get("items")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0) as i64
    };
    let default_limit = if is_read { 8192 } else { 8 };
    let source_limit = as_i64(payload.get("source_limit")).unwrap_or(default_limit);
    let mut smaller_limit = (source_limit / 2).min(extent / 2);
    if smaller_limit < 1 {
        return json!({"stop": true, "next_limit": 0});
    }
    if let Some(planned) = as_i64(payload.get("planned")) {
        smaller_limit = (source_limit - 1).min(planned);
    }
    json!({
        "stop": false,
        "next_limit": smaller_limit,
    })
}

pub fn build_artifact_unavailable_result(payload: &Value) -> Value {
    let kind = s(payload.get("kind"));
    let artifact_ref = payload
        .get("artifact_ref")
        .cloned()
        .unwrap_or(Value::String(String::new()));
    let next_action = if kind == "unresolved" {
        "Unknown or expired artifact reference. Quote the artifactRef exactly as returned; historical evidence is not recovered by repeating the source tool."
    } else {
        "Historical evidence is unavailable. A separately authorized source call is a new observation, not recovery."
    };
    json!({
        "status": "error",
        "artifactRef": artifact_ref,
        "error": {
            "code": "artifact_unavailable",
            "coverage": "unavailable",
            "retryable": false,
            "nextAction": next_action,
        },
    })
}

pub fn finalize_artifact_handler_view(payload: &Value) -> Value {
    const MAX_MEDIA_REPLAY: usize = 8;
    const MEDIA_REF_PREFIX: &str = "tofu-media:";

    let fn_name = s(payload.get("fn_name"));
    let is_batch = truthy(payload.get("is_batch"));
    let succeeded = truthy(payload.get("succeeded"));
    let raw_arguments = payload.get("raw_arguments").unwrap_or(&Value::Null);
    let batch_key = s(payload.get("batch_key"));

    let mut media_refs: Vec<(String, String)> = Vec::new();
    if fn_name == "read_tool_artifact" {
        if is_batch {
            if let Some(items) = payload
                .get("batch_result")
                .and_then(|b| b.get("items"))
                .and_then(Value::as_array)
            {
                for item in items {
                    if item.get("status").and_then(Value::as_str) == Some("ok") {
                        media_refs.extend(artifacts::media_descriptors_of(item));
                    }
                }
            }
        } else if succeeded {
            if let Some(result) = payload.get("result") {
                media_refs = artifacts::media_descriptors_of(result);
            }
        }
    }

    let media_capped = media_refs.len() > MAX_MEDIA_REPLAY;
    media_refs.truncate(MAX_MEDIA_REPLAY);

    let batch_size = raw_arguments
        .get(&batch_key)
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let title = if batch_size > 0 {
        format!("{batch_size} artifact operations")
    } else {
        truncate_chars(&s(raw_arguments.get("artifact_ref")), 96)
    };

    let media_items: Vec<Value> = media_refs
        .iter()
        .enumerate()
        .map(|(idx, (r, mime))| {
            let ext = artifacts::mime_ext(mime);
            let media_id = r.strip_prefix(MEDIA_REF_PREFIX).unwrap_or(r.as_str());
            json!({
                "ref": r,
                "media_id": media_id,
                "mime": mime,
                "format": ext,
                "filename": format!("artifact-media-{}.{ext}", idx + 1),
            })
        })
        .collect();

    json!({
        "media_items": media_items,
        "media_capped": media_capped,
        "retention_coverage": if media_capped { "partial" } else { "complete" },
        "title": title,
        "snippet": if succeeded {
            "bounded artifact results"
        } else {
            "artifact read partially or fully failed"
        },
        "badge": if succeeded { "" } else { "❌ failed" },
        "final_status": if succeeded { "done" } else { "error" },
    })
}

// ── 5. handlers/code_exec.py ────────────────────────────────────────────────

pub fn append_bounded_partial_output(payload: &Value) -> Value {
    let text = s(payload.get("text"));
    let mut prefix = s(payload.get("partial_prefix"));
    let mut suffix = s(payload.get("partial_suffix"));
    let mut total = as_usize(payload.get("partial_total_chars")).unwrap_or(0);
    let limit = as_usize(payload.get("limit")).unwrap_or(1).max(1);
    let prefix_limit = as_usize(payload.get("partial_prefix_limit")).unwrap_or(limit * 3 / 4);
    let suffix_limit = as_usize(payload.get("partial_suffix_limit"))
        .unwrap_or_else(|| (limit - prefix_limit).max(1));

    if !text.is_empty() {
        let chars: Vec<char> = text.chars().collect();
        total += chars.len();
        let prefix_len = prefix.chars().count();
        let prefix_room = prefix_limit.saturating_sub(prefix_len);
        let rest_slice = if prefix_room > 0 {
            let take = prefix_room.min(chars.len());
            prefix.extend(&chars[..take]);
            &chars[take..]
        } else {
            &chars[..]
        };
        if !rest_slice.is_empty() {
            let mut tail_chars: Vec<char> = suffix.chars().collect();
            tail_chars.extend_from_slice(rest_slice);
            let keep = suffix_limit.min(tail_chars.len());
            suffix = tail_chars[tail_chars.len() - keep..].iter().collect();
        }
    }

    let rendered = gates::render_bounded_partial_output(total, &prefix, &suffix, limit);
    json!({
        "partial_prefix": prefix,
        "partial_suffix": suffix,
        "partial_total_chars": total,
        "rendered": rendered,
        "truncated": total > limit,
    })
}

pub fn build_code_exec_terminal_meta(payload: &Value) -> Value {
    let cmd = s(payload.get("cmd"));
    let tool_content = s(payload.get("tool_content"));
    let backgrounded = truthy(payload.get("backgrounded"))
        || tool_content.contains("[Command moved to background:");
    let parsed = gates::parse_code_exec_terminal(&cmd, &tool_content, backgrounded);
    let not_run = truthy(parsed.get("notRun"));
    let timed_out = truthy(parsed.get("timedOut"));
    let interrupted = truthy(parsed.get("interrupted"));
    let exit_code = parsed.get("exitCode").cloned().unwrap_or(Value::Null);
    let output_text = s(parsed.get("outputText"));

    let mut meta = Map::new();
    meta.insert(
        "toolName".to_string(),
        Value::String("code_exec".to_string()),
    );
    meta.insert("command".to_string(), Value::String(cmd));

    if not_run {
        let reason = tool_content.trim().to_string();
        let badge = s(payload.get("not_run_badge"));
        meta.insert("output".to_string(), Value::String(reason.clone()));
        meta.insert("reason".to_string(), Value::String(reason));
        meta.insert("exitCode".to_string(), Value::String("not-run".to_string()));
        meta.insert("notRun".to_string(), Value::Bool(true));
        meta.insert("timedOut".to_string(), Value::Bool(false));
        if !badge.is_empty() {
            meta.insert("badge".to_string(), Value::String(badge));
        }
    } else if backgrounded {
        meta.insert("output".to_string(), Value::String(output_text));
        meta.insert(
            "exitCode".to_string(),
            Value::String("background".to_string()),
        );
        meta.insert("timedOut".to_string(), Value::Bool(false));
        meta.insert("backgrounded".to_string(), Value::Bool(true));
        meta.insert("badge".to_string(), Value::String("background".to_string()));
    } else {
        meta.insert("output".to_string(), Value::String(output_text));
        meta.insert(
            "exitCode".to_string(),
            if timed_out {
                Value::String("timeout".to_string())
            } else {
                exit_code
            },
        );
        meta.insert("timedOut".to_string(), Value::Bool(timed_out));
        if interrupted {
            meta.insert("interrupted".to_string(), Value::Bool(true));
            meta.insert(
                "badge".to_string(),
                Value::String("interrupted".to_string()),
            );
        }
    }

    let bg_id = s(payload.get("background_command_id"));
    if !bg_id.is_empty() {
        meta.insert("backgroundCommandId".to_string(), Value::String(bg_id));
    }
    if truthy(payload.get("grep_search_intercepted")) {
        meta.insert("grepSearchIntercepted".to_string(), Value::Bool(true));
    }

    json!({
        "meta": Value::Object(meta),
        "not_run": not_run,
        "backgrounded": backgrounded,
        "timed_out": timed_out,
        "interrupted": interrupted,
    })
}

pub fn build_code_exec_preflight_meta(payload: &Value) -> Value {
    let kind = s(payload.get("kind"));
    let cmd = s(payload.get("command"));
    match kind.as_str() {
        "redirected" => {
            let ok = truthy(payload.get("ok"));
            let tool_content = s(payload.get("tool_content"));
            let badge = s(payload.get("badge"));
            let mut meta = json!({
                "toolName": "code_exec",
                "command": cmd,
                "output": tool_content,
                "exitCode": if ok { "0" } else { "not-run" },
                "timedOut": false,
                "badge": badge,
                "authenticatedDownloadRedirected": true,
            });
            if let Some(receipt) = payload.get("receipt").filter(|v| truthy(Some(v))) {
                meta["serverStagingReceipt"] = receipt.clone();
            }
            json!({
                "meta": meta,
                "status": if ok { "done" } else { "error" },
            })
        }
        "deferred_refusal" => {
            let refusal = s(payload.get("refusal"));
            json!({
                "meta": {
                    "toolName": "code_exec",
                    "command": cmd,
                    "output": refusal,
                    "exitCode": "not-run",
                    "notRun": true,
                    "timedOut": false,
                    "badge": "unsupported",
                },
                "status": "error",
            })
        }
        _ => {
            // "explicit_background"
            let tool_content = s(payload.get("tool_content"));
            let bg_cmd_id = s(payload.get("background_command_id"));
            json!({
                "meta": {
                    "toolName": "code_exec",
                    "command": cmd,
                    "output": tool_content,
                    "exitCode": "background",
                    "timedOut": false,
                    "backgrounded": true,
                    "backgroundCommandId": bg_cmd_id,
                    "badge": "background",
                },
                "status": "done",
            })
        }
    }
}

pub fn format_kill_background_result(payload: &Value) -> Value {
    let command_id = s(payload.get("command_id"));
    if command_id.is_empty() {
        return json!({
            "tool_content": "Error: command_id is required.",
            "source": "BackgroundCommand",
            "title": "Missing command_id",
            "snippet": "No command_id provided",
            "badge": "error",
        });
    }
    let killed = truthy(payload.get("killed"));
    let (tool_content, badge) = if killed {
        (
            format!("Background command {command_id} kill signalled."),
            "killed",
        )
    } else {
        (
            format!("Background command {command_id} not found or already finished."),
            "error",
        )
    };
    json!({
        "tool_content": tool_content,
        "source": "BackgroundCommand",
        "title": command_id,
        "snippet": truncate_chars(&tool_content, 200),
        "badge": badge,
    })
}

// ── 6. handlers/poll.py ─────────────────────────────────────────────────────

pub fn build_poll_dashboard_meta(payload: &Value) -> Value {
    let tool_content = s(payload.get("tool_content"));
    let snippet = first_line(&tool_content).to_string();
    let badge = if tool_content.starts_with("Background") {
        "running"
    } else {
        "done"
    };
    json!({
        "source": "Poll",
        "title": "Background handles",
        "snippet": snippet,
        "badge": badge,
    })
}

pub fn assemble_poll_sections(payload: &Value) -> Value {
    let mut sections: Vec<String> = payload
        .get("sections")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|v| s(Some(v))).collect())
        .unwrap_or_default();
    let unknown: Vec<String> = payload
        .get("unknown")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|v| s(Some(v))).collect())
        .unwrap_or_default();
    let dashboard = s(payload.get("dashboard"));
    let ids_count = as_usize(payload.get("ids_count")).unwrap_or(0);

    if !unknown.is_empty() {
        sections.push(format!(
            "Unknown handle(s): {}.\n{dashboard}",
            unknown.join(", ")
        ));
    }
    let tool_content = sections.join("\n\n");
    json!({
        "tool_content": tool_content,
        "meta_spec": {
            "source": "Poll",
            "title": format!("poll {ids_count} handle(s)"),
            "snippet": truncate_chars(&tool_content, 200),
            "badge": "done",
        },
    })
}

pub fn format_kill_batch_outcome(payload: &Value) -> Value {
    let outcomes = payload
        .get("outcomes")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if outcomes.is_empty() {
        return json!({
            "tool_content": "Error: id is required.",
            "killed_count": 0,
            "meta_spec": {
                "source": "Kill",
                "title": "Missing id",
                "snippet": "No id provided",
                "badge": "error",
            },
        });
    }

    let mut sections: Vec<String> = Vec::with_capacity(outcomes.len());
    let mut killed = 0usize;
    for entry in outcomes {
        let out = gateway_project::format_kill_handle_outcome(
            &s(entry.get("handle_id")),
            &s(entry.get("kind")),
            &s(entry.get("status")),
            truthy(entry.get("killed_ok")),
            truthy(entry.get("cancelled_pending")),
        );
        sections.push(s(out.get("line")));
        if truthy(out.get("killed")) {
            killed += 1;
        }
    }
    let tool_content = sections.join("\n");
    json!({
        "tool_content": tool_content,
        "killed_count": killed,
        "meta_spec": {
            "source": "Kill",
            "title": format!("kill {} handle(s)", outcomes.len()),
            "snippet": truncate_chars(&tool_content, 200),
            "badge": if killed > 0 { "killed" } else { "error" },
        },
    })
}

// ── 7. handlers/memory.py ───────────────────────────────────────────────────

const CLAIM_FIELDS: &[&str] = &["name", "description", "trigger", "body"];
const LIFECYCLE_FIELDS: &[&str] = &["status", "status_reason", "superseded_by"];

pub fn plan_memory_operation(payload: &Value) -> RpcResult<Value> {
    let fn_name = s(payload.get("fn_name"));
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
    let project_enabled = truthy(payload.get("project_enabled"));
    let project_path = payload
        .get("project_path")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty());
    let cfg = payload.get("cfg").unwrap_or(&Value::Null);
    let is_third_party = truthy(payload.get("is_third_party"));
    let is_dispatch = truthy(payload.get("is_dispatch_task"));
    let lead_role = s(payload.get("lead_role"));

    let proj = if project_enabled {
        cfg.get("canonicalProjectPath")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .or(project_path)
    } else {
        None
    };

    let mut extra_paths: Vec<String> = Vec::new();
    if let Some(p_root) = proj {
        let all_paths = cfg
            .get("canonicalProjectPaths")
            .filter(|v| truthy(Some(v)))
            .or_else(|| cfg.get("projectPaths"))
            .and_then(Value::as_array);
        if let Some(arr) = all_paths {
            let mut seen = HashSet::new();
            for item in arr {
                let p = s(Some(item));
                if !p.is_empty() && p != p_root && seen.insert(p.clone()) {
                    extra_paths.push(p);
                }
            }
        }
    }

    let mut provenance = Map::new();
    provenance.insert(
        "source_class".to_string(),
        Value::String("agent_report".to_string()),
    );
    provenance.insert(
        "conversation_id".to_string(),
        Value::String(s(payload.get("conv_id"))),
    );
    provenance.insert(
        "turn_id".to_string(),
        Value::String(s(payload.get("turn_id"))),
    );
    let at_iso = s(payload.get("at_iso"));
    if !at_iso.is_empty() {
        provenance.insert("at".to_string(), Value::String(at_iso));
    }
    if !lead_role.is_empty() {
        provenance.insert("recorded_by".to_string(), Value::String(lead_role.clone()));
    }

    match fn_name.as_str() {
        "create_memory" => {
            if is_third_party {
                return Err(RpcError::value_error(
                    "Memory writes are unavailable while handling third-party text",
                ));
            }
            let repeat_of = s(fn_args.get("repeat_of"));
            let record_as_new = s(payload.get("record_as_new"));
            let mut repeat_updates = Map::new();
            for key in ["name", "description", "trigger", "body", "tags"] {
                if let Some(v) = fn_args.get(key).filter(|v| !v.is_null()) {
                    repeat_updates.insert(key.to_string(), v.clone());
                }
            }
            let scope = {
                let sc = s(fn_args.get("scope"));
                if !sc.is_empty() {
                    sc
                } else if proj.is_some() {
                    "project".to_string()
                } else {
                    "global".to_string()
                }
            };
            let action = if repeat_of.is_empty() {
                "check_or_create"
            } else if repeat_of != record_as_new {
                "supersede_repeat"
            } else {
                "create_new"
            };
            Ok(json!({
                "action": action,
                "project_path": proj,
                "extra_paths": extra_paths,
                "provenance": Value::Object(provenance),
                "repeat_of": repeat_of,
                "repeat_updates": Value::Object(repeat_updates),
                "scope": scope,
            }))
        }
        "update_memory" => {
            if is_third_party {
                return Err(RpcError::value_error(
                    "Memory writes are unavailable while handling third-party text",
                ));
            }
            let model_update_fields: HashSet<String> = payload
                .get("model_update_fields")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(|v| s(Some(v))).collect())
                .unwrap_or_default();
            if fn_args.get("verdict").is_some_and(|v| !v.is_null()) {
                let mut others: Vec<String> = model_update_fields
                    .iter()
                    .filter(|k| k.as_str() != "verdict")
                    .filter(|k| fn_args.get(k.as_str()).is_some_and(|v| !v.is_null()))
                    .cloned()
                    .collect();
                if !others.is_empty() {
                    others.sort();
                    return Err(RpcError::value_error(format!(
                        "verdict is recorded alone; change {} in a separate update_memory call",
                        others.join(", ")
                    )));
                }
                if !is_dispatch || !lead_role.is_empty() {
                    return Err(RpcError::value_error(
                        "A verdict settles only when a reviewer accepts a project Worker result; outside one, disprove with status=disproved and evidence",
                    ));
                }
                return Ok(json!({
                    "action": "verdict",
                    "project_path": proj,
                    "extra_paths": extra_paths,
                    "provenance": Value::Object(provenance),
                }));
            }
            let mut updates = Map::new();
            if let Some(obj) = fn_args.as_object() {
                for (k, v) in obj {
                    if model_update_fields.contains(k) && !v.is_null() {
                        updates.insert(k.clone(), v.clone());
                    }
                }
            }
            let has_claim = CLAIM_FIELDS.iter().any(|k| updates.contains_key(*k));
            let has_lifecycle = LIFECYCLE_FIELDS.iter().any(|k| updates.contains_key(*k));
            if has_claim && has_lifecycle {
                return Err(RpcError::value_error(
                    "A correction (name, description, trigger or body) is saved as a new version; change status in a separate update_memory call",
                ));
            }
            Ok(json!({
                "action": if has_claim { "supersede" } else { "update" },
                "project_path": proj,
                "extra_paths": extra_paths,
                "provenance": Value::Object(provenance),
                "updates": Value::Object(updates),
            }))
        }
        "delete_memory" => {
            if is_third_party {
                return Err(RpcError::value_error(
                    "Memory writes are unavailable while handling third-party text",
                ));
            }
            Ok(json!({
                "action": "delete",
                "project_path": proj,
                "extra_paths": extra_paths,
            }))
        }
        "merge_memories" => {
            if is_third_party {
                return Err(RpcError::value_error(
                    "Memory writes are unavailable while handling third-party text",
                ));
            }
            let scope = {
                let sc = s(fn_args.get("scope"));
                if !sc.is_empty() {
                    sc
                } else if proj.is_some() {
                    "project".to_string()
                } else {
                    "global".to_string()
                }
            };
            Ok(json!({
                "action": "merge",
                "project_path": proj,
                "extra_paths": extra_paths,
                "provenance": Value::Object(provenance),
                "scope": scope,
            }))
        }
        "search_memories" => {
            let mode = {
                let m = s(fn_args.get("mode"));
                if m.is_empty() {
                    "lessons".to_string()
                } else {
                    m
                }
            };
            if mode != "lessons" && mode != "owner" {
                return Err(RpcError::value_error("mode must be lessons or owner"));
            }
            let memory_id = s(fn_args.get("memory_id"));
            if (!memory_id.is_empty() || mode == "owner") && is_third_party {
                return Err(RpcError::value_error(
                    "The owner-memory lookup is unavailable while handling third-party text",
                ));
            }
            let action = if !memory_id.is_empty() {
                "explain"
            } else if mode == "owner" {
                "search_owner"
            } else {
                "search_lessons"
            };
            Ok(json!({
                "action": action,
                "mode": mode,
                "project_path": proj,
                "extra_paths": extra_paths,
            }))
        }
        _ => Err(RpcError::value_error(format!(
            "Unknown memory operation: {fn_name}"
        ))),
    }
}

pub fn format_memory_outcome(payload: &Value) -> Value {
    let kind = s(payload.get("kind"));
    let fn_name = s(payload.get("fn_name"));
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);

    let snippet_src = {
        let d = s(fn_args.get("description"));
        if !d.is_empty() {
            d
        } else {
            s(fn_args.get("memory_id"))
        }
    };
    let snippet = truncate_chars(&snippet_src, 120);

    let (content, badge, title, memory_ok) = match kind.as_str() {
        "verdict" => {
            let lesson_name = s(payload.get("lesson_name"));
            let lesson_id = s(payload.get("lesson_id"));
            let verdict_result = s(payload.get("verdict_result"));
            let effect = if verdict_result == "confirmed" {
                "verified"
            } else {
                "disproved"
            };
            (
                format!(
                    "Verdict recorded for **{lesson_name}** (id: {lesson_id}): it becomes \
                     {effect} when a reviewer accepts this result; until then nothing changes."
                ),
                "🧾 verdict".to_string(),
                format!("🧾 Memory: {lesson_name}"),
                true,
            )
        }
        "delete" => {
            let sid = s(payload.get("sid"));
            if truthy(payload.get("deleted")) {
                (
                    format!("Memory deleted: {sid}"),
                    "🗑️ deleted".to_string(),
                    format!("🗑️ Memory: {sid}"),
                    true,
                )
            } else {
                (
                    format!("Memory not found: {sid}"),
                    "❌ not found".to_string(),
                    format!("🗑️ Memory: {sid}"),
                    true,
                )
            }
        }
        "search_explain" => {
            let memory_id = s(payload.get("memory_id"));
            (
                s(payload.get("content")),
                "🔍 looked up".to_string(),
                format!("🔍 Memory: {}", truncate_chars(&memory_id, 80)),
                true,
            )
        }
        "search_owner_empty" => (
            "Please provide search keywords.".to_string(),
            "🔍 searched".to_string(),
            "🔍 Owner memory: (empty)".to_string(),
            true,
        ),
        "search_owner" => {
            let query = s(payload.get("query"));
            (
                s(payload.get("content")),
                "🔍 searched".to_string(),
                format!("🔍 Owner memory: {}", truncate_chars(&query, 80)),
                true,
            )
        }
        "search_lessons" => {
            let query = s(payload.get("query"));
            let label = if query.is_empty() {
                "(empty)".to_string()
            } else {
                truncate_chars(&query, 80)
            };
            (
                s(payload.get("content")),
                "🔍 searched".to_string(),
                format!("🔍 Memory search: {label}"),
                true,
            )
        }
        "error" => {
            let error_msg = s(payload.get("error"));
            (
                format!("Failed to {}: {error_msg}", fn_name.replace('_', " ")),
                "❌ failed".to_string(),
                format!("❌ {fn_name}: error"),
                false,
            )
        }
        _ => (
            s(payload.get("content")),
            s(payload.get("badge")),
            s(payload.get("title")),
            truthy(payload.get("memory_ok")),
        ),
    };

    json!({
        "content": content,
        "badge": if memory_ok { badge } else { "❌ failed".to_string() },
        "title": title,
        "snippet": snippet,
        "memory_ok": memory_ok,
        "extra": {"memoryOk": memory_ok},
    })
}

// ── 8. handlers/_background_command.py ──────────────────────────────────────

pub fn is_round_awaiting_stdin(payload: &Value) -> bool {
    let tool_rounds = payload
        .get("tool_rounds")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let round_num =
        payload
            .get("round_num")
            .and_then(|v| if v.is_null() { None } else { as_i64(Some(v)) });
    let tool_call_id = s(payload.get("tool_call_id"));

    for row in tool_rounds {
        let Some(robj) = row.as_object() else {
            continue;
        };
        if robj.get("status").and_then(Value::as_str) != Some("awaiting_stdin") {
            continue;
        }
        let row_tc_id = s(robj.get("toolCallId"));
        if round_num.is_none()
            || row_tc_id.is_empty()
            || (as_i64(robj.get("roundNum")) == round_num && row_tc_id == tool_call_id)
        {
            return true;
        }
    }
    false
}

pub fn evaluate_command_handoff_state(payload: &Value) -> Value {
    let mode = s(payload.get("mode"));
    if mode == "poll_trigger" {
        let spawned_at = as_f64(payload.get("spawned_at"));
        let now = as_f64(payload.get("now")).unwrap_or(0.0);
        let handoff_after_s = as_f64(payload.get("handoff_after_s")).unwrap_or(0.0);
        let timed_handoff = spawned_at.is_some_and(|st| now - st >= handoff_after_s);
        let steered = truthy(payload.get("steered"));
        let manually_requested = truthy(payload.get("manually_requested"));
        let trigger = timed_handoff || steered || manually_requested;
        let trigger_label = if manually_requested {
            "operator request"
        } else if timed_handoff {
            "elapsed-time"
        } else {
            "operator steer"
        };
        return json!({
            "should_attempt": trigger,
            "timed_handoff": timed_handoff,
            "trigger_label": trigger_label,
        });
    }

    if truthy(payload.get("finished")) {
        return json!({"allowed": false, "reason": "no_active_command", "clear_prev_result": false});
    }
    if !truthy(payload.get("pid_live")) {
        return json!({"allowed": false, "reason": "no_active_command", "clear_prev_result": false});
    }
    let aborted = truthy(payload.get("aborted"));
    let task_status = {
        let st = s(payload.get("task_status"));
        if st.is_empty() {
            "running".to_string()
        } else {
            st
        }
    };
    let abort_event_set = truthy(payload.get("abort_event_set"));
    if aborted || task_status != "running" || abort_event_set {
        return json!({"allowed": false, "reason": "task_not_running", "clear_prev_result": false});
    }
    if truthy(payload.get("command_interrupting")) {
        return json!({"allowed": false, "reason": "command_interrupting", "clear_prev_result": false});
    }
    if truthy(payload.get("awaiting_stdin")) {
        return json!({"allowed": false, "reason": "awaiting_stdin", "clear_prev_result": false});
    }

    if let Some(prev) = payload.get("existing_result").and_then(Value::as_object) {
        if prev.get("reason").and_then(Value::as_str) != Some("awaiting_stdin") {
            return json!({
                "allowed": false,
                "return_existing": true,
                "existing_result": Value::Object(prev.clone()),
                "clear_prev_result": false,
            });
        }
        return json!({
            "allowed": true,
            "reason": "",
            "clear_prev_result": true,
        });
    }

    json!({
        "allowed": true,
        "reason": "",
        "clear_prev_result": false,
    })
}

pub fn format_background_completion_envelope(payload: &Value) -> Value {
    let command_id = s(payload.get("command_id"));
    let command = s(payload.get("command"));
    let exc_type = s(payload.get("exc_type"));
    let result_text = if !exc_type.is_empty() {
        let exc_msg = s(payload.get("exc_message"));
        format!(
            "$ {command}\n\nBackground execution failed with {exc_type}: {exc_msg}\n[exit code: -1]"
        )
    } else {
        s(payload.get("result"))
    };
    let status_fields = payload.get("status_fields").unwrap_or(&Value::Null);
    let mut env = gateway_project::build_background_completion_envelope(
        &command_id,
        &command,
        &result_text,
        status_fields,
    );
    let timestamp_ms = as_i64(payload.get("timestamp_ms"));
    let queue_id = s(payload.get("queue_id"));
    if let Some(obj) = env.as_object_mut() {
        let text = obj
            .get("payload")
            .cloned()
            .unwrap_or(Value::String(String::new()));
        let record = obj.get("record").cloned().unwrap_or(Value::Null);
        obj.insert("worker_result".to_string(), Value::String(result_text));
        if let Some(ts) = timestamp_ms {
            obj.insert(
                "queue_message".to_string(),
                json!({
                    "text": text,
                    "_backgroundCommand": command_id,
                    "_backgroundCommandCompletion": record,
                    "timestamp": ts,
                }),
            );
        }
        if !queue_id.is_empty() {
            obj.insert(
                "inbox_extra".to_string(),
                json!({
                    "queueId": queue_id,
                    "commandId": command_id,
                    "command": command,
                    "backgroundCommand": record,
                }),
            );
        }
    }
    env
}

// ── 9. handlers/browser.py + paper_build.py + skills.py + misc/_agents.py ───

pub fn build_browser_tool_meta(payload: &Value) -> Value {
    let fn_name = s(payload.get("fn_name"));
    let display_text = s(payload.get("display_text"));
    let is_screenshot = truthy(payload.get("is_screenshot"));
    let has_typed_error = truthy(payload.get("has_typed_error"));
    let is_read_tab = truthy(payload.get("is_read_tab"));
    let chars = display_text.chars().count();

    let mut meta = Map::new();
    meta.insert("title".to_string(), Value::String(fn_name.clone()));
    meta.insert("source".to_string(), Value::String("Browser".to_string()));
    meta.insert("fetched".to_string(), Value::Bool(true));
    meta.insert("fetchedChars".to_string(), json!(chars));
    meta.insert("url".to_string(), Value::String(String::new()));
    meta.insert(
        "snippet".to_string(),
        Value::String(truncate_chars(&display_text, 120).replace('\n', " ")),
    );
    meta.insert("badge".to_string(), Value::String(format!("{chars} chars")));

    let tab_title = s(payload.get("tab_title"));
    if !tab_title.is_empty() {
        meta.insert("tabTitle".to_string(), Value::String(tab_title));
    }

    if is_read_tab {
        let original_url = s(payload.get("original_url"));
        let shown_url = s(payload.get("shown_url"));
        if !original_url.is_empty() && shown_url == original_url {
            meta.insert("url".to_string(), Value::String(original_url));
        }
    }

    if is_screenshot {
        let data_url = s(payload.get("screenshot_data_url"));
        if !data_url.is_empty() {
            let fmt = {
                let f = s(payload.get("screenshot_format"));
                if f.is_empty() {
                    "png".to_string()
                } else {
                    f
                }
            };
            meta.insert(
                "imageDataUris".to_string(),
                json!([{
                    "uri": data_url,
                    "format": fmt,
                    "filename": format!("screenshot.{fmt}"),
                }]),
            );
        }
    }

    let badge_res = presenters::compute_browser_badge(
        &fn_name,
        &display_text,
        chars,
        is_screenshot,
        has_typed_error,
    );
    if let Some(b) = badge_res.get("badge").filter(|v| !v.is_null()) {
        meta.insert("badge".to_string(), b.clone());
    }
    if let Some(sn) = badge_res.get("snippet").filter(|v| !v.is_null()) {
        meta.insert("snippet".to_string(), sn.clone());
    }

    let has_evidence = !s(meta.get("url")).is_empty();
    let final_status = if has_typed_error { "error" } else { "done" };
    json!({
        "meta": Value::Object(meta),
        "status": final_status,
        "has_evidence": has_evidence,
    })
}

pub fn build_paper_build_request(payload: &Value) -> Value {
    let fn_name = s(payload.get("fn_name"));
    let conv_id = s(payload.get("conv_id"));
    if conv_id.is_empty() {
        return json!({
            "ok": false,
            "content": format!("{fn_name} 需要一个会话上下文；当前调用没有会话标识。"),
            "status": "done",
        });
    }
    let document = payload.get("document").unwrap_or(&Value::Null);
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
    let request_id = s(payload.get("request_id"));
    let task_id = {
        let t = s(payload.get("task_id"));
        if t.is_empty() {
            request_id.clone()
        } else {
            t
        }
    };
    let source = {
        let from_document = s(document.get("source"));
        let from_args = s(fn_args.get("source"));
        if !from_document.is_empty() {
            from_document
        } else if !from_args.is_empty() {
            from_args
        } else {
            "local".to_string()
        }
    };
    if !matches!(source.as_str(), "local" | "overleaf") {
        return json!({
            "ok": false,
            "content": format!("{fn_name} does not support this paper source."),
            "status": "done",
        });
    }
    let first = |key: &str| {
        let from_document = s(document.get(key));
        if from_document.is_empty() {
            s(fn_args.get(key))
        } else {
            from_document
        }
    };
    let main_file = first("main_file");
    let engine = {
        // The Overleaf binder owns compiler settings and accepts only `auto`.
        if source == "overleaf" {
            "auto".to_string()
        } else {
            let e = s(fn_args.get("engine"));
            if e.is_empty() {
                "auto".to_string()
            } else {
                e
            }
        }
    };
    let subscriber_id = truncate_chars(&format!("agent:{task_id}"), 160);
    let mut request = Map::new();
    request.insert("source".into(), Value::String(source.clone()));
    request.insert("conv_id".into(), Value::String(conv_id));
    request.insert("request_id".into(), Value::String(request_id));
    request.insert("subscriber_id".into(), Value::String(subscriber_id));
    request.insert("engine".into(), Value::String(engine));
    if source == "overleaf" {
        request.insert("project_id".into(), Value::String(first("project_id")));
        request.insert("mcp_server".into(), Value::String(first("mcp_server")));
        if !main_file.is_empty() {
            request.insert("main_file".into(), Value::String(main_file));
        }
        let document_id = first("document_id");
        if !document_id.is_empty() {
            request.insert("document_id".into(), Value::String(document_id));
        }
    } else {
        let doc_path = {
            let p = s(document.get("path"));
            if !p.is_empty() {
                p
            } else {
                main_file.clone()
            }
        };
        request.insert("path".into(), Value::String(doc_path));
        request.insert(
            "project_root".into(),
            Value::String(s(document.get("project_root"))),
        );
        request.insert("main_file".into(), Value::String(main_file));
    }
    if let Some(venue_year) = fn_args.get("venue_year").filter(|value| {
        value
            .as_i64()
            .is_some_and(|year| (1..=9999).contains(&year))
    }) {
        request.insert("venue_year".into(), venue_year.clone());
    }
    json!({
        "ok": true,
        "request": Value::Object(request),
    })
}
pub fn format_paper_build_outcome(payload: &Value) -> Value {
    let fn_name = s(payload.get("fn_name"));
    let kind = s(payload.get("kind"));
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
    let deadline_s = as_i64(payload.get("deadline_seconds")).unwrap_or(220);

    let (content, status) = match kind.as_str() {
        "timeout" => (
            format!(
                "构建在 {deadline_s} 秒内未完成（队列或编译超时）。可稍后用 action=diagnostics 查询，或重新调用 compile。"
            ),
            "error".to_string(),
        ),
        "aborted" => (
            "本次构建随会话中断而取消；如需验证请重新调用 paper_build。".to_string(),
            "done".to_string(),
        ),
        "no_result" => {
            let err_msg = s(payload.get("error_message"));
            let terminal = s(payload.get("terminal"));
            let detail = if !err_msg.is_empty() { err_msg } else { terminal };
            (format!("构建未产生结果：{detail}"), "error".to_string())
        }
        "unexpected" => (
            "paper_build 内部错误；构建服务状态未受影响，可重试。".to_string(),
            "error".to_string(),
        ),
        _ => (
            s(payload.get("content")),
            {
                let st = s(payload.get("status"));
                if st.is_empty() {
                    "done".to_string()
                } else {
                    st
                }
            },
        ),
    };

    let headline = first_line(&content);
    let badge = if fn_name == "paper_build" {
        if status == "done" && headline.contains("成功") {
            "✓ 编译成功"
        } else if status == "error" {
            "✗ 编译失败"
        } else {
            ""
        }
    } else {
        ""
    };
    let title = {
        let p = s(fn_args.get("path"));
        if !p.is_empty() {
            p
        } else if fn_name == "paper_layout" {
            "论文版面".to_string()
        } else {
            "论文构建".to_string()
        }
    };

    json!({
        "content": content,
        "status": status,
        "meta_spec": {
            "source": "PaperBuild",
            "title": title,
            "snippet": truncate_chars(headline, 160),
            "badge": badge,
            "write_ok_false": status != "done",
        },
    })
}

pub fn finalize_skill_tool_outcome(payload: &Value) -> Value {
    let fn_name = s(payload.get("fn_name"));
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
    let content = s(payload.get("content"));
    let mut status = {
        let st = s(payload.get("status"));
        if st.is_empty() {
            "done".to_string()
        } else {
            st
        }
    };
    let ok = presenters::skill_content_is_ok(&status, &content);
    if !ok && status == "done" {
        status = "error".to_string();
    }

    let title = {
        let explicit = s(payload.get("title"));
        if !explicit.is_empty() {
            explicit
        } else {
            let sid = s(fn_args.get("skill_id"));
            if !sid.is_empty() {
                sid
            } else {
                let cid = s(fn_args.get("catalog_id"));
                if !cid.is_empty() {
                    cid
                } else {
                    s(fn_args.get("query"))
                }
            }
        }
    };

    let default_success_badge = match fn_name.as_str() {
        "load_skill" => "📦 loaded",
        "read_skill_resource" => "",
        _ => "📦 ready",
    };
    let mut badge = if ok {
        default_success_badge.to_string()
    } else {
        "❌ blocked".to_string()
    };

    let usage_receipt = payload.get("usage_receipt").filter(|v| v.is_object());
    if let Some(receipt) = usage_receipt {
        if fn_name == "request_skill_install" {
            badge = if receipt.get("status").and_then(Value::as_str) == Some("loaded") {
                "📦 installed · loaded".to_string()
            } else {
                "⚠️ installed · read unavailable".to_string()
            };
        }
    }
    if let Some(sb) = payload.get("search_badge").and_then(Value::as_str) {
        badge = sb.to_string();
    }

    json!({
        "ok": ok,
        "status": status,
        "meta_spec": {
            "source": "Skill",
            "title": title,
            "snippet": truncate_chars(first_line(&content), 160),
            "badge": badge,
            "write_ok_false": status != "done",
        },
    })
}

pub fn plan_agent_desktop_outcome(payload: &Value) -> Value {
    let kind = s(payload.get("kind"));
    match kind.as_str() {
        "desktop_params" => {
            let mut params = payload
                .get("fn_args")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let selector = params.remove("device");
            if let Some(sel) = &selector {
                if !sel.is_null() && !sel.is_string() {
                    return json!({
                        "ok": false,
                        "error_text": "Desktop Agent Error: device must be an agent ID or device name string",
                    });
                }
            }
            json!({
                "ok": true,
                "selector": selector.unwrap_or(Value::Null),
                "params": Value::Object(params),
            })
        }
        "desktop_error" => {
            let error = s(payload.get("error"));
            let hint = s(payload.get("offline_hint"));
            json!({
                "text": format!("Desktop Agent Error: {error}{hint}"),
            })
        }
        "desktop_post_build" => {
            let tc = payload.get("tool_content").unwrap_or(&Value::Null);
            if tc.is_object() && truthy(tc.get("__screenshot__")) {
                let fallback = {
                    let f = s(tc.get("_text_fallback"));
                    if f.is_empty() {
                        "Screenshot captured".to_string()
                    } else {
                        f
                    }
                };
                return json!({
                    "has_snippet": true,
                    "snippet": truncate_chars(&fallback, 120),
                });
            }
            json!({"has_snippet": false})
        }
        "scheduler_actor_error" => {
            let is_refused = truthy(payload.get("is_scheduler_refused"));
            let detail = if is_refused {
                format!(
                    "{} (code: {})",
                    s(payload.get("error_message")),
                    s(payload.get("error_code"))
                )
            } else {
                "scheduler authority is unavailable; refused (fail closed). Retry once storage answers.".to_string()
            };
            json!({
                "text": format!("Error: {detail} Nothing changed."),
            })
        }
        _ => json!({"ok": false}),
    }
}

// ── 10. Bonus handlers/ sub-200 files ───────────────────────────────────────

pub fn validate_mcp_local_path_declaration(payload: &Value) -> RpcResult<Value> {
    let info = payload.get("info").unwrap_or(&Value::Null);
    let contract = payload.get("contract").unwrap_or(&Value::Null);
    let meta_key = {
        let k = s(contract.get("x-metadata-key"));
        if k.is_empty() {
            "tofu/local-paths".to_string()
        } else {
            k
        }
    };
    let metadata = info.get("meta").and_then(Value::as_object);

    let declaration = if let Some(raw_decl) = metadata.and_then(|m| m.get(&meta_key)) {
        // Strict v1 schema check matching contracts/mcp_local_paths_v1.schema.json
        let Some(dobj) = raw_decl.as_object() else {
            return Ok(json!({"status": "schema_invalid"}));
        };
        let allowed_top = ["version", "filesystem", "parameters"];
        if dobj.keys().any(|k| !allowed_top.contains(&k.as_str()))
            || dobj.get("version") != Some(&json!(1))
            || dobj.get("filesystem") != Some(&Value::String("server-local".to_string()))
        {
            return Ok(json!({"status": "schema_invalid"}));
        }
        let Some(params) = dobj.get("parameters").and_then(Value::as_object) else {
            return Ok(json!({"status": "schema_invalid"}));
        };
        if params.is_empty() || params.len() > 16 {
            return Ok(json!({"status": "schema_invalid"}));
        }
        for (_field, pval) in params {
            let Some(pobj) = pval.as_object() else {
                return Ok(json!({"status": "schema_invalid"}));
            };
            if pobj.keys().any(|k| k != "access" && k != "create_parents") {
                return Ok(json!({"status": "schema_invalid"}));
            }
            if !matches!(
                pobj.get("access").and_then(Value::as_str),
                Some("read" | "write")
            ) {
                return Ok(json!({"status": "schema_invalid"}));
            }
            if let Some(cp) = pobj.get("create_parents") {
                if !cp.is_boolean() {
                    return Ok(json!({"status": "schema_invalid"}));
                }
            }
        }
        raw_decl.clone()
    } else {
        let server_name = s(info.get("server_name"));
        let tool_name = s(info.get("tool_name"));
        let legacy = contract
            .get("x-legacy-adapters")
            .and_then(|a| a.get(&server_name))
            .and_then(|srv| srv.get(&tool_name));
        let Some(fields) = legacy.filter(|v| v.is_object()) else {
            return Ok(json!({"status": "none", "declaration": Value::Null}));
        };
        json!({
            "version": 1,
            "filesystem": "server-local",
            "parameters": fields,
        })
    };

    let empty_map = Map::new();
    let input_props = info
        .get("input_schema")
        .and_then(|i| i.get("properties"))
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty());
    let props = input_props
        .or_else(|| {
            info.get("openai_def")
                .and_then(|o| o.get("function"))
                .and_then(|f| f.get("parameters"))
                .and_then(|p| p.get("properties"))
                .and_then(Value::as_object)
        })
        .unwrap_or(&empty_map);

    if let Some(params) = declaration.get("parameters").and_then(Value::as_object) {
        for (field, policy) in params {
            let field_type = props
                .get(field)
                .and_then(|p| p.get("type"))
                .and_then(Value::as_str);
            if field_type != Some("string") {
                return Err(RpcError::value_error(format!(
                    "local path capability {} requires a string schema; refresh MCP discovery",
                    py_repr_str(field)
                )));
            }
            if truthy(policy.get("create_parents"))
                && policy.get("access").and_then(Value::as_str) != Some("write")
            {
                return Err(RpcError::value_error(
                    "create_parents is only valid for output files",
                ));
            }
        }
    }

    Ok(json!({
        "status": "ok",
        "declaration": declaration,
    }))
}

pub fn evaluate_mcp_local_path_policy(payload: &Value) -> RpcResult<Value> {
    let stage = s(payload.get("stage"));
    if stage == "preflight" {
        if s(payload.get("server_transport")) != "stdio" {
            return Err(RpcError::value_error(
                "server-local file routing requires a local stdio MCP server; remote paths are not host files",
            ));
        }
        if truthy(payload.get("project_remote")) {
            return Err(RpcError::value_error(
                "desktop project files are not server-local MCP files",
            ));
        }
        let has_task_id = !s(payload.get("task_id")).is_empty();
        let uid_valid = payload
            .get("user_id")
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_i64)
            .is_some_and(|id| id > 0);
        if !has_task_id || !uid_valid {
            return Err(RpcError::value_error(
                "local file routing requires an owned task",
            ));
        }
        return Ok(json!({"ok": true}));
    }

    // stage == "validate_field"
    let field = s(payload.get("field"));
    let path_chars_limit = as_usize(payload.get("path_chars_limit")).unwrap_or(4096);
    let path_components_limit = as_usize(payload.get("path_components_limit")).unwrap_or(64);

    if let Some(raw_val) = payload.get("raw_value") {
        let Some(st) = raw_val.as_str() else {
            return Err(RpcError::value_error(format!(
                "{field}: expected a nonempty bounded local file path"
            )));
        };
        if st.trim().is_empty() || st.chars().count() > path_chars_limit || st.contains('\0') {
            return Err(RpcError::value_error(format!(
                "{field}: expected a nonempty bounded local file path"
            )));
        }
        if stage == "validate_raw" {
            return Ok(json!({"ok": true}));
        }
    }

    let target_str = s(payload.get("target"));
    let resolved_str = s(payload.get("resolved"));
    let target = Path::new(&target_str);
    let resolved = Path::new(&resolved_str);
    if target.components().count() > path_components_limit {
        return Err(RpcError::value_error(format!(
            "{field}: path exceeds component budget"
        )));
    }

    let roots = payload
        .get("roots")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let lexical: Vec<&Value> = roots
        .iter()
        .filter(|r| {
            let rp = s(r.get("path"));
            !rp.is_empty() && target.starts_with(Path::new(&rp))
        })
        .collect();

    if lexical.is_empty() {
        let desc: Vec<String> = roots
            .iter()
            .map(|r| {
                let label = s(r.get("label"));
                let rp = s(r.get("path"));
                let ro = if r.get("access").and_then(Value::as_str) == Some("ro") {
                    " (read-only)"
                } else {
                    ""
                };
                format!("{label}={rp}{ro}")
            })
            .collect();
        return Err(RpcError::value_error(format!(
            "{field}: {} is outside this task workspace roots ({}); use a relative path (resolved under the primary root) or rootname:relative/path",
            py_repr_str(&target_str),
            desc.join(", ")
        )));
    }

    let matching: Vec<&Value> = lexical
        .into_iter()
        .filter(|r| {
            let rres = s(r.get("resolved_path"));
            !rres.is_empty() && resolved.starts_with(Path::new(&rres))
        })
        .collect();

    if matching.is_empty() {
        return Err(RpcError::value_error(format!(
            "{field}: {} crosses a symlink that leaves its workspace root (resolves to {})",
            py_repr_str(&target_str),
            py_repr_str(&resolved_str)
        )));
    }

    let owner = matching
        .into_iter()
        .max_by_key(|r| s(r.get("path")).chars().count())
        .unwrap();
    let owner_path = s(owner.get("path"));

    let access = s(payload.get("access"));
    let create_parents = truthy(payload.get("create_parents"));
    let target_exists = truthy(payload.get("target_exists"));
    let target_is_file = truthy(payload.get("target_is_file"));
    let parent_is_dir = truthy(payload.get("parent_is_dir"));

    if access == "write" {
        if target_exists && !target_is_file {
            return Err(RpcError::value_error(format!(
                "{field}: output must be a file"
            )));
        }
        if !create_parents && !parent_is_dir {
            return Err(RpcError::value_error(format!(
                "{field}: output parent does not exist; create it explicitly"
            )));
        }
    } else if !target_is_file {
        return Err(RpcError::value_error(format!(
            "{field}: input file does not exist at {}; use the file write receipt",
            py_repr_str(&target_str)
        )));
    }

    Ok(json!({
        "ok": true,
        "owner_path": owner_path,
    }))
}

pub fn format_mcp_local_path_receipt(payload: &Value) -> Value {
    let result_text = s(payload.get("result_text"));
    let is_error = truthy(payload.get("is_error"));
    let trimmed = result_text.trim_start();
    let looks_err = is_error
        || trimmed.starts_with("MCP Error")
        || trimmed.starts_with("MCP tool error")
        || trimmed.starts_with("Error")
        || trimmed.starts_with('❌');
    if looks_err {
        return json!({"append": false, "receipt": ""});
    }
    let resolved_fields = payload
        .get("resolved_fields")
        .cloned()
        .unwrap_or_else(|| json!({}));
    // Python json.dumps(..., ensure_ascii=False) uses ", " and ": "
    let encoded = py_json_dumps_default(&resolved_fields);
    json!({
        "append": true,
        "receipt": format!("\nResolved local MCP files: {encoded}"),
    })
}

fn py_json_dumps_default(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}: {}",
                        serde_json::to_string(k).unwrap_or_default(),
                        py_json_dumps_default(v)
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(py_json_dumps_default).collect();
            format!("[{}]", parts.join(", "))
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

pub fn format_paper_citation_insert_outcome(payload: &Value) -> Value {
    let bib_rel = s(payload.get("bib_rel"));
    let key = s(payload.get("key"));
    let added = truthy(payload.get("added"));
    let created = truthy(payload.get("created"));
    let has_anchor = truthy(payload.get("has_anchor"));
    let tex_rel = s(payload.get("tex_rel"));
    let inserted = truthy(payload.get("inserted"));
    let referenced = truthy(payload.get("referenced"));

    let mut lines: Vec<String> = Vec::new();
    if added {
        lines.push(format!(
            "已将真实文献条目追加到 `{bib_rel}`{}（键 `{key}`，可撤销）。",
            if created { "（新建）" } else { "" }
        ));
    } else {
        lines.push(format!(
            "条目已存在于 `{bib_rel}`（键 `{key}`），按去重跳过。"
        ));
    }
    if has_anchor {
        if inserted {
            lines.push(format!(
                "已在 `{tex_rel}` 锚点后插入 \\cite{{{key}}}（可撤销）。"
            ));
        } else {
            lines.push(format!(
                "`{tex_rel}` 锚点处已存在 \\cite{{{key}}}，无需重复插入。"
            ));
        }
    }
    if !referenced {
        let stem = if bib_rel.to_ascii_lowercase().ends_with(".bib") && bib_rel.len() >= 4 {
            &bib_rel[..bib_rel.len() - 4]
        } else {
            bib_rel.as_str()
        };
        let basename = bib_rel.rsplit('/').next().unwrap_or(bib_rel.as_str());
        lines.push(format!(
            "注意：未在任何 .tex 源中发现引用该文献库的 \\bibliography{{{stem}}} 或 \
             \\addbibresource{{{basename}}}；请添加其一（并确认已加载 \
             natbib/biblatex），否则参考文献不会输出。"
        ));
    }
    lines.push(
        "完成后请调用 paper_build 复验编译（undefined citation 会在诊断中报告）；投稿前建议运行 paper_citation_audit。"
            .to_string(),
    );
    let content = lines.join("\n");
    json!({
        "content": content,
        "status": "done",
    })
}

pub fn format_paper_quality_outcome(payload: &Value) -> Value {
    let fn_name = s(payload.get("fn_name"));
    let status = {
        let st = s(payload.get("status"));
        if st.is_empty() {
            "done".to_string()
        } else {
            st
        }
    };
    let mut content = s(payload.get("content"));

    if payload.get("kind").and_then(Value::as_str) == Some("check") {
        let scope = s(payload.get("scope"));
        let has_pdf_receipt = truthy(payload.get("has_pdf_receipt"));
        let mut notes: Vec<String> = Vec::new();
        if scope != "all" && scope != "source" {
            notes.push(format!("已按 scope={scope} 跳过源码检查。"));
        }
        if scope == "all" || scope == "pdf" {
            if !has_pdf_receipt {
                notes.push(
                    "PDF 检查跳过：该文档还没有成功的已保留构建；先调用 paper_build 编译一次，再复验。"
                        .to_string(),
                );
            }
        } else {
            notes.push(format!("已按 scope={scope} 跳过 PDF 检查。"));
        }
        if !notes.is_empty() {
            content.push('\n');
            content.push_str(&notes.join("\n"));
        }
    } else if payload.get("kind").and_then(Value::as_str) == Some("review") {
        let focus = s(payload.get("focus")).trim().to_string();
        if !focus.is_empty() {
            content = format!("用户指定的审稿重点：{focus}\n\n{content}");
        }
    }

    let headline = first_line(&content);
    let badge = if fn_name == "paper_check" && status == "done" {
        if headline.starts_with('✓') {
            "✓ 就绪"
        } else if headline.starts_with('✗') {
            "✗ 有错误"
        } else {
            ""
        }
    } else {
        ""
    };
    let title = match fn_name.as_str() {
        "paper_check" => "投稿检查",
        "paper_review" => "论文审稿",
        "paper_scaffold" => "论文骨架",
        _ => "论文质量",
    };

    json!({
        "content": content,
        "status": status,
        "meta_spec": {
            "source": "PaperQuality",
            "title": title,
            "snippet": truncate_chars(headline, 160),
            "badge": badge,
            "write_ok_false": status != "done",
        },
    })
}

fn check_overleaf_declared(info: &Value, contract: &Value) -> bool {
    let Some(iobj) = info.as_object() else {
        return false;
    };
    let proto = contract.get("x-mcp-write-protocol").unwrap_or(&Value::Null);
    let control_field = s(proto.get("control_field"));
    let meta_key = s(proto.get("metadata_key"));
    let Some(metadata) = iobj
        .get("meta")
        .and_then(Value::as_object)
        .and_then(|m| m.get(&meta_key))
        .and_then(Value::as_object)
    else {
        return false;
    };
    let sv_is_int = metadata
        .get("schema_version")
        .filter(|v| !v.is_boolean())
        .and_then(Value::as_i64)
        == Some(1);
    if !sv_is_int
        || metadata.len() != 2
        || metadata.get("source").and_then(Value::as_str) != Some("overleaf")
    {
        return false;
    }
    let tool_name = s(iobj.get("tool_name"));
    let write_tools = contract.get("x-mcp-write-tools").and_then(Value::as_object);
    if !write_tools.is_some_and(|wt| wt.contains_key(&tool_name)) {
        return false;
    }
    if iobj.get("read_only_hint") != Some(&Value::Bool(false)) {
        return false;
    }
    let Some(defs) = contract.get("$defs").and_then(Value::as_object) else {
        return false;
    };
    let Some(expected_control) = defs.get("OverleafWriteControlV1") else {
        return false;
    };
    let actual_control = iobj
        .get("openai_def")
        .and_then(|o| o.get("function"))
        .and_then(|f| f.get("parameters"))
        .and_then(|p| p.get("properties"))
        .and_then(|pr| pr.get(&control_field));
    if actual_control != Some(expected_control) {
        return false;
    }
    let Some(receipt_def_base) = defs
        .get("OverleafWriteReceiptV1")
        .and_then(Value::as_object)
    else {
        return false;
    };
    let mut expected_receipt = receipt_def_base.clone();
    expected_receipt.insert("$defs".to_string(), Value::Object(defs.clone()));
    iobj.get("output_schema") == Some(&Value::Object(expected_receipt))
}

pub fn validate_overleaf_write_capability(payload: &Value) -> Value {
    let info = payload.get("info").unwrap_or(&Value::Null);
    let contract = payload.get("contract").unwrap_or(&Value::Null);
    let meta_key = s(contract
        .get("x-mcp-write-protocol")
        .and_then(|p| p.get("metadata_key")));
    let declared = check_overleaf_declared(info, contract);
    let advertised = info
        .as_object()
        .and_then(|o| o.get("meta"))
        .and_then(Value::as_object)
        .is_some_and(|m| m.contains_key(&meta_key));

    if advertised && !declared {
        return json!({
            "action": "refuse",
            "error_text": "MCP Error: File-write capability changed; refresh the MCP connection.",
        });
    }
    if !declared {
        return json!({"action": "passthrough"});
    }

    let owner_ok = payload
        .get("owner")
        .filter(|v| !v.is_boolean())
        .and_then(|v| match v {
            Value::Number(n) => n.as_i64(),
            Value::String(st) => st.trim().parse::<i64>().ok(),
            _ => None,
        })
        .filter(|&id| id > 0);
    let has_task_id = !s(payload.get("task_id")).is_empty();
    let rel_path_ok = truthy(payload.get("relative_path_ok"));

    let Some(owner) = owner_ok.filter(|_| has_task_id && rel_path_ok) else {
        return json!({
            "action": "refuse",
            "error_text": "MCP Error: File write requires an owned task and project-relative path.",
        });
    };

    json!({
        "action": "dispatch",
        "owner": owner,
    })
}

pub fn validate_overleaf_write_receipt(payload: &Value) -> Value {
    let info = payload.get("info").unwrap_or(&Value::Null);
    let current = payload.get("current").unwrap_or(&Value::Null);
    let contract = payload.get("contract").unwrap_or(&Value::Null);
    let has_structured = truthy(payload.get("has_structured_json"));

    let invalid = || {
        json!({
            "valid": false,
            "error_text": "MCP Error: File-write confirmation is invalid. Inspect the remote project before retrying.",
        })
    };

    if !has_structured || !check_overleaf_declared(current, contract) {
        return invalid();
    }
    for key in [
        "server_name",
        "tool_name",
        "openai_def",
        "output_schema",
        "meta",
    ] {
        if current.get(key) != info.get(key) {
            return invalid();
        }
    }

    let Some(receipt) = payload.get("receipt").and_then(Value::as_object) else {
        return invalid();
    };
    let request_id = s(payload.get("request_id"));
    let owner = as_i64(payload.get("owner")).unwrap_or(0);
    let expected_project_id = payload.get("project_id");
    if receipt.get("request_id").and_then(Value::as_str) != Some(request_id.as_str())
        || receipt
            .get("owner_user_id")
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_i64)
            != Some(owner)
        || receipt.get("project_id") != expected_project_id
    {
        return invalid();
    }

    let expected_path = s(payload.get("expected_path"));
    let tool_name = s(info.get("tool_name"));
    let expected_action = contract
        .get("x-mcp-write-tools")
        .and_then(|wt| wt.get(&tool_name))
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(entries) = receipt.get("file_changes").and_then(Value::as_array) else {
        return invalid();
    };
    let normalized_entry_paths = payload
        .get("normalized_entry_paths")
        .and_then(Value::as_array);
    let source_revision = receipt
        .get("source_revision")
        .cloned()
        .unwrap_or(Value::Null);

    let mut stamped: Vec<Value> = Vec::with_capacity(entries.len());
    for (idx, entry) in entries.iter().enumerate() {
        let Some(eobj) = entry.as_object() else {
            return invalid();
        };
        let norm_path = normalized_entry_paths
            .and_then(|arr| arr.get(idx))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| s(eobj.get("path")));
        if norm_path != expected_path
            || eobj.get("action").and_then(Value::as_str) != Some(expected_action)
        {
            return invalid();
        }
        let mut row = eobj.clone();
        row.insert("sourceRevision".to_string(), source_revision.clone());
        stamped.push(Value::Object(row));
    }

    json!({
        "valid": true,
        "entries": stamped,
    })
}

// ── RPC entry points ────────────────────────────────────────────────────────

pub fn rpc_build_download_outcome(payload: &Value) -> RpcResult<Value> {
    Ok(build_download_outcome(payload))
}
pub fn rpc_check_fetch_url_scheme(payload: &Value) -> RpcResult<Value> {
    Ok(check_fetch_url_scheme(payload))
}
pub fn rpc_classify_fetch_url_outcome(payload: &Value) -> RpcResult<Value> {
    Ok(classify_fetch_url_outcome(payload))
}
pub fn rpc_prepare_web_search_options(payload: &Value) -> RpcResult<Value> {
    Ok(prepare_web_search_options(payload))
}
pub fn rpc_finalize_web_search_outcome(payload: &Value) -> RpcResult<Value> {
    Ok(finalize_web_search_outcome(payload))
}
pub fn rpc_validate_browser_staging_receipt(payload: &Value) -> RpcResult<Value> {
    Ok(validate_browser_staging_receipt(payload))
}
pub fn rpc_assemble_web_search_result(payload: &Value) -> RpcResult<Value> {
    Ok(assemble_web_search_result(payload))
}
pub fn rpc_format_fetch_url_content(payload: &Value) -> RpcResult<Value> {
    Ok(format_fetch_url_content(payload))
}
pub fn rpc_assemble_fetch_batch_parts(payload: &Value) -> RpcResult<Value> {
    Ok(assemble_fetch_batch_parts(payload))
}
pub fn rpc_validate_and_format_server_download(payload: &Value) -> RpcResult<Value> {
    Ok(validate_and_format_server_download(payload))
}
pub fn rpc_dedup_batch_result_bodies(payload: &Value) -> RpcResult<Value> {
    Ok(dedup_batch_result_bodies(payload))
}
pub fn rpc_retain_fetch_sources_plan(payload: &Value) -> RpcResult<Value> {
    Ok(retain_fetch_sources_plan(payload))
}
pub fn rpc_format_focused_fetch_passages(payload: &Value) -> RpcResult<Value> {
    Ok(format_focused_fetch_passages(payload))
}
pub fn rpc_fetch_failure_text(payload: &Value) -> RpcResult<Value> {
    Ok(fetch_failure_text(payload))
}
pub fn rpc_finalize_artifact_batch_wrapper(payload: &Value) -> RpcResult<Value> {
    Ok(finalize_artifact_batch_wrapper(payload))
}
pub fn rpc_compute_artifact_refit_limit(payload: &Value) -> RpcResult<Value> {
    Ok(compute_artifact_refit_limit(payload))
}
pub fn rpc_build_artifact_unavailable_result(payload: &Value) -> RpcResult<Value> {
    Ok(build_artifact_unavailable_result(payload))
}
pub fn rpc_finalize_artifact_handler_view(payload: &Value) -> RpcResult<Value> {
    Ok(finalize_artifact_handler_view(payload))
}
pub fn rpc_append_bounded_partial_output(payload: &Value) -> RpcResult<Value> {
    Ok(append_bounded_partial_output(payload))
}
pub fn rpc_build_code_exec_terminal_meta(payload: &Value) -> RpcResult<Value> {
    Ok(build_code_exec_terminal_meta(payload))
}
pub fn rpc_build_code_exec_preflight_meta(payload: &Value) -> RpcResult<Value> {
    Ok(build_code_exec_preflight_meta(payload))
}
pub fn rpc_format_kill_background_result(payload: &Value) -> RpcResult<Value> {
    Ok(format_kill_background_result(payload))
}
pub fn rpc_build_poll_dashboard_meta(payload: &Value) -> RpcResult<Value> {
    Ok(build_poll_dashboard_meta(payload))
}
pub fn rpc_assemble_poll_sections(payload: &Value) -> RpcResult<Value> {
    Ok(assemble_poll_sections(payload))
}
pub fn rpc_format_kill_batch_outcome(payload: &Value) -> RpcResult<Value> {
    Ok(format_kill_batch_outcome(payload))
}
pub fn rpc_plan_memory_operation(payload: &Value) -> RpcResult<Value> {
    plan_memory_operation(payload)
}
pub fn rpc_format_memory_outcome(payload: &Value) -> RpcResult<Value> {
    Ok(format_memory_outcome(payload))
}
pub fn rpc_is_round_awaiting_stdin(payload: &Value) -> RpcResult<Value> {
    Ok(Value::Bool(is_round_awaiting_stdin(payload)))
}
pub fn rpc_evaluate_command_handoff_state(payload: &Value) -> RpcResult<Value> {
    Ok(evaluate_command_handoff_state(payload))
}
pub fn rpc_format_background_completion_envelope(payload: &Value) -> RpcResult<Value> {
    Ok(format_background_completion_envelope(payload))
}
pub fn rpc_build_browser_tool_meta(payload: &Value) -> RpcResult<Value> {
    Ok(build_browser_tool_meta(payload))
}
pub fn rpc_build_paper_build_request(payload: &Value) -> RpcResult<Value> {
    Ok(build_paper_build_request(payload))
}
pub fn rpc_format_paper_build_outcome(payload: &Value) -> RpcResult<Value> {
    Ok(format_paper_build_outcome(payload))
}
pub fn rpc_finalize_skill_tool_outcome(payload: &Value) -> RpcResult<Value> {
    Ok(finalize_skill_tool_outcome(payload))
}
pub fn rpc_plan_agent_desktop_outcome(payload: &Value) -> RpcResult<Value> {
    Ok(plan_agent_desktop_outcome(payload))
}
pub fn rpc_validate_mcp_local_path_declaration(payload: &Value) -> RpcResult<Value> {
    validate_mcp_local_path_declaration(payload)
}
pub fn rpc_evaluate_mcp_local_path_policy(payload: &Value) -> RpcResult<Value> {
    evaluate_mcp_local_path_policy(payload)
}
pub fn rpc_format_mcp_local_path_receipt(payload: &Value) -> RpcResult<Value> {
    Ok(format_mcp_local_path_receipt(payload))
}
pub fn rpc_format_paper_citation_insert_outcome(payload: &Value) -> RpcResult<Value> {
    Ok(format_paper_citation_insert_outcome(payload))
}
pub fn rpc_format_paper_quality_outcome(payload: &Value) -> RpcResult<Value> {
    Ok(format_paper_quality_outcome(payload))
}
pub fn rpc_validate_overleaf_write_capability(payload: &Value) -> RpcResult<Value> {
    Ok(validate_overleaf_write_capability(payload))
}
pub fn rpc_validate_overleaf_write_receipt(payload: &Value) -> RpcResult<Value> {
    Ok(validate_overleaf_write_receipt(payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_core_and_handlers_ops() {
        let rej = check_fetch_url_scheme(&json!({"target_url": "file:///etc/passwd"}));
        assert_eq!(rej["allowed"], false);
        assert_eq!(rej["result"]["reason"], "rejected");

        let ok_sch = check_fetch_url_scheme(&json!({"target_url": "https://example.com/a"}));
        assert_eq!(ok_sch["allowed"], true);

        let dl = build_download_outcome(
            &json!({"kind": "direct_staging_error", "code": "server_download_disk_headroom"}),
        );
        assert_eq!(dl["retryable"], true);
        assert_eq!(dl["error_code"], "server_download_disk_headroom");

        let fetch_cls = classify_fetch_url_outcome(&json!({
            "target_url": "https://example.com/x",
            "fetch_diag": {"http_status": 429, "detail": "Too many", "retry_after": "12"},
            "retry_after_action": "Wait 12s.",
            "withheld_notice": "Browser withheld.",
        }));
        assert_eq!(fetch_cls["result"]["reason"], "fetch_failed:http_429");
        assert!(fetch_cls["result"]["error_msg"]
            .as_str()
            .unwrap()
            .contains("Browser withheld."));

        let receipt = validate_browser_staging_receipt(&json!({
            "transfer_id": "tx1234567890abcdef",
            "candidate": "/tmp/fetched/browser_1.bin",
            "in_root": true,
            "basename": "browser_1.bin",
            "prefix": "browser_",
            "is_file": true,
            "actual_size": 10,
            "declared_size": 10,
            "expected_sha256": "a".repeat(64),
            "actual_sha256": "a".repeat(64),
        }));
        assert_eq!(receipt["valid"], true);

        let dedup = dedup_batch_result_bodies(&json!({
            "results": [{"url": "https://a.com", "full_content": "hello"}],
            "query_index": 2,
            "seen_body_urls": {"https://a.com": 1},
            "per_query_budget": 1000,
        }));
        assert!(dedup["results"][0]["full_content"]
            .as_str()
            .unwrap()
            .contains("Search 1"));
    }

    #[test]
    fn artifacts_code_exec_poll_and_bg_ops() {
        let wrapped = finalize_artifact_batch_wrapper(&json!({
            "mode": "index_raw",
            "results": [{"status": "ok", "content": "hi"}, null],
        }));
        assert_eq!(wrapped["succeeded"], false);
        assert_eq!(wrapped["wrapper"]["status"], "partial_failure");
        assert_eq!(wrapped["wrapper"]["items"][1]["index"], 1);

        let lim = compute_artifact_refit_limit(&json!({
            "fn_name": "read_tool_artifact",
            "result": {"content": "x".repeat(200)},
            "source_limit": 500,
        }));
        assert_eq!(lim["stop"], false);
        assert_eq!(lim["next_limit"], 100);

        let partial = append_bounded_partial_output(&json!({
            "text": "abcdef",
            "partial_prefix": "",
            "partial_suffix": "",
            "partial_total_chars": 0,
            "limit": 4,
            "partial_prefix_limit": 2,
            "partial_suffix_limit": 2,
        }));
        assert_eq!(partial["truncated"], true);
        assert_eq!(partial["partial_prefix"], "ab");
        assert_eq!(partial["partial_suffix"], "ef");

        assert!(is_round_awaiting_stdin(&json!({
            "tool_rounds": [{"status": "awaiting_stdin", "roundNum": 2, "toolCallId": "tc1"}],
            "round_num": 2,
            "tool_call_id": "tc1",
        })));

        let kill_out = format_kill_batch_outcome(&json!({
            "outcomes": [{"handle_id": "bg_1", "kind": "command", "status": "running", "killed_ok": true}],
        }));
        assert_eq!(kill_out["killed_count"], 1);
        assert_eq!(kill_out["meta_spec"]["badge"], "killed");
    }

    #[test]
    fn code_exec_terminal_preflight_and_kill_meta() {
        let terminal = build_code_exec_terminal_meta(&json!({
            "cmd": "sleep 1",
            "tool_content": "out",
            "backgrounded": false,
            "not_run_badge": "",
            "background_command_id": "bg_9",
            "grep_search_intercepted": true,
        }));
        assert_eq!(terminal["meta"]["toolName"], "code_exec");
        assert_eq!(terminal["meta"]["backgroundCommandId"], "bg_9");
        assert_eq!(terminal["meta"]["grepSearchIntercepted"], true);

        let preflight = build_code_exec_preflight_meta(&json!({
            "kind": "redirected",
            "command": "wget https://example.com/a.zip",
            "tool_content": "staged",
            "ok": true,
            "badge": "download",
            "receipt": {"staged": true},
        }));
        assert_eq!(preflight["status"], "done");
        assert_eq!(preflight["meta"]["authenticatedDownloadRedirected"], true);
        assert_eq!(preflight["meta"]["serverStagingReceipt"]["staged"], true);

        let killed = format_kill_background_result(&json!({
            "command_id": "bg_9", "killed": true,
        }));
        assert_eq!(killed["badge"], "killed");
        assert_eq!(
            killed["tool_content"],
            "Background command bg_9 kill signalled."
        );
        let missing = format_kill_background_result(&json!({"command_id": ""}));
        assert_eq!(missing["badge"], "error");
        assert_eq!(missing["title"], "Missing command_id");
    }

    #[test]
    fn agent_desktop_plan_and_outcome_helpers() {
        let bad = plan_agent_desktop_outcome(&json!({
            "kind": "desktop_params",
            "fn_args": {"device": 5},
        }));
        assert_eq!(bad["ok"], false);
        assert!(bad["error_text"]
            .as_str()
            .unwrap()
            .contains("device must be an agent ID"));

        let good = plan_agent_desktop_outcome(&json!({
            "kind": "desktop_params",
            "fn_args": {"device": "mac", "action": "click"},
        }));
        assert_eq!(good["ok"], true);
        assert_eq!(good["selector"], "mac");
        assert_eq!(good["params"]["action"], "click");
        assert!(good["params"].get("device").is_none());

        let error = plan_agent_desktop_outcome(&json!({
            "kind": "desktop_error",
            "error": "offline",
            "offline_hint": " (device may reconnect)",
        }));
        assert_eq!(
            error["text"],
            "Desktop Agent Error: offline (device may reconnect)"
        );

        let shot = plan_agent_desktop_outcome(&json!({
            "kind": "desktop_post_build",
            "tool_content": {"__screenshot__": true},
        }));
        assert_eq!(shot["snippet"], "Screenshot captured");

        let scheduler = plan_agent_desktop_outcome(&json!({
            "kind": "scheduler_actor_error",
            "is_scheduler_refused": true,
            "error_message": "no grant",
            "error_code": "scheduler_refused",
        }));
        assert_eq!(
            scheduler["text"],
            "Error: no grant (code: scheduler_refused) Nothing changed."
        );
    }

    #[test]
    fn memory_browser_paper_skills_and_mcp_ops() {
        let err = plan_memory_operation(&json!({
            "fn_name": "update_memory",
            "fn_args": {"name": "a", "status": "disproved"},
            "model_update_fields": ["name", "status"],
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "ValueError");

        let bmeta = build_browser_tool_meta(&json!({
            "fn_name": "browser_read_page",
            "display_text": "Page body text",
            "is_read_tab": true,
            "original_url": "https://example.com",
            "shown_url": "https://example.com",
        }));
        assert_eq!(bmeta["has_evidence"], true);
        assert_eq!(bmeta["meta"]["badge"], "14 chars");

        let pqual = format_paper_quality_outcome(&json!({
            "fn_name": "paper_check",
            "kind": "check",
            "scope": "source",
            "content": "✓ All clear",
            "status": "done",
        }));
        assert_eq!(pqual["meta_spec"]["badge"], "✓ 就绪");
        assert!(pqual["content"].as_str().unwrap().contains("跳过 PDF 检查"));

        let decl = validate_mcp_local_path_declaration(&json!({
            "info": {
                "meta": {"tofu/local-paths": {"version": 1, "filesystem": "server-local", "parameters": {"out": {"access": "write", "create_parents": true}}}},
                "input_schema": {"properties": {"out": {"type": "string"}}},
            },
            "contract": {"x-metadata-key": "tofu/local-paths"},
        }))
        .unwrap();
        assert_eq!(decl["status"], "ok");

        let rcpt = format_mcp_local_path_receipt(&json!({
            "result_text": "OK",
            "is_error": false,
            "resolved_fields": {"out": "/proj/a.txt"},
        }));
        assert_eq!(rcpt["append"], true);
        assert!(rcpt["receipt"]
            .as_str()
            .unwrap()
            .contains("Resolved local MCP files:"));
    }

    #[test]
    fn paper_build_request_preserves_the_bound_source() {
        let local = build_paper_build_request(&json!({
            "fn_name": "paper_build", "conv_id": "conv", "request_id": "req", "task_id": "task",
            "document": {
                "source": "local", "path": "main.tex",
                "project_root": "/project", "main_file": "main.tex",
            },
            "fn_args": {"engine": "xelatex"},
        }));
        assert_eq!(local["request"]["source"], "local");
        assert_eq!(local["request"]["path"], "main.tex");
        assert_eq!(local["request"]["project_root"], "/project");
        assert_eq!(local["request"]["engine"], "xelatex");

        let overleaf = build_paper_build_request(&json!({
            "fn_name": "paper_build", "conv_id": "conv", "request_id": "req", "task_id": "task",
            "document": {
                "source": "overleaf", "project_id": "0123456789abcdef01234567",
                "mcp_server": "overleaf", "main_file": "sections/main.tex",
                "document_id": "d".repeat(64),
            },
            "fn_args": {"engine": "xelatex", "source": "overleaf"},
        }));
        assert_eq!(overleaf["request"]["source"], "overleaf");
        assert_eq!(
            overleaf["request"]["project_id"],
            "0123456789abcdef01234567"
        );
        assert_eq!(overleaf["request"]["mcp_server"], "overleaf");
        assert_eq!(overleaf["request"]["main_file"], "sections/main.tex");
        assert_eq!(overleaf["request"]["engine"], "auto");
        assert!(overleaf["request"].get("path").is_none());
        assert!(overleaf["request"].get("project_root").is_none());

        let invalid = build_paper_build_request(
            &json!({"conv_id": "conv", "document": {"source": "desktop"}}),
        );
        assert_eq!(invalid["ok"], false);
    }
}
