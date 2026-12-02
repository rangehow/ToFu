//! Pure-Rust domain logic for `lib/tasks_pkg/handlers/search/{_core,_handlers}.py`,
//! `lib/tasks_pkg/handlers/memory.py`, `lib/tasks_pkg/handlers/_adapter.py`,
//! `lib/tasks_pkg/handlers/mcp.py`, and `lib/tasks_pkg/handlers/_mcp_local_paths.py`.

use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::OnceLock;
use url::Url;

use crate::error::RpcError;
use crate::handlers::presenters::oversized_query_refusal;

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

fn format_commas_u64(n: u64) -> String {
    let raw = n.to_string();
    let mut out = String::with_capacity(raw.len() + raw.len() / 3);
    for (i, ch) in raw.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

/// Pure-Rust RFC 3174 SHA-1 (no extra crate dependency, 100% safe Rust).
fn sha1_hex(input: &[u8]) -> String {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut data = input.to_vec();
    data.push(0x80);
    while (data.len() % 64) != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in data.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }
    format!("{h0:08x}{h1:08x}{h2:08x}{h3:08x}{h4:08x}")
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn safe_stem_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^A-Za-z0-9._-]").unwrap())
}

const SOFT_BLOCK_MARKERS: &[&str] = &[
    "only available in certain regions",
    "app unavailable",
    "not available in your country",
    "not available in your region",
    "this content is not available in your",
    "access denied from your location",
    "service is unavailable in your area",
];

pub fn is_textual_content_type(ct: &str) -> bool {
    let c = ct.split(';').next().unwrap_or("").trim().to_lowercase();
    if c.is_empty() {
        return false;
    }
    c.starts_with("text/") || c == "application/xhtml+xml" || c == "application/xml"
}

pub fn looks_soft_blocked(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let head: String = text.chars().take(1500).collect::<String>().to_lowercase();
    SOFT_BLOCK_MARKERS.iter().any(|m| head.contains(m))
}

pub fn looks_like_html_download(content_type: &str, head_text: &str) -> bool {
    let base = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if base == "text/html" || base == "application/xhtml+xml" {
        return true;
    }
    let sample = head_text.trim_start().to_lowercase();
    sample.starts_with("<!doctype html")
        || sample.starts_with("<html")
        || sample.starts_with("<head")
        || sample.starts_with("<body")
}

fn split_ext_posix(path: &str) -> (&str, &str) {
    let base = path.rsplit('/').next().unwrap_or(path);
    if let Some(dot) = base.rfind('.') {
        let prefix = &base[..dot];
        if !prefix.is_empty() && !prefix.chars().all(|c| c == '.') {
            return (prefix, &base[dot..]);
        }
    }
    (base, "")
}

pub fn ext_for_asset(target_url: &str, content_type: &str, guessed_ext: &str) -> String {
    let path = Url::parse(target_url)
        .ok()
        .map(|u| percent_decode(u.path()))
        .unwrap_or_default();
    let (_, ext) = split_ext_posix(&path);
    if !ext.is_empty() {
        return ext.to_lowercase();
    }
    let base_ct = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if base_ct.is_empty() {
        return String::new();
    }
    if guessed_ext == ".jpe" {
        ".jpg".to_string()
    } else {
        guessed_ext.to_string()
    }
}

pub fn safe_filename(target_url: &str, ext: &str) -> String {
    let path = Url::parse(target_url)
        .ok()
        .map(|u| percent_decode(u.path()))
        .unwrap_or_default();
    let (raw_stem, _) = split_ext_posix(&path);
    let cleaned = safe_stem_re().replace_all(raw_stem, "_");
    let stem: String = cleaned.trim_matches('_').chars().take(64).collect();
    let digest = &sha1_hex(target_url.as_bytes())[..10];
    if stem.is_empty() {
        format!("{digest}{ext}")
    } else {
        format!("{stem}-{digest}{ext}")
    }
}

pub fn build_staged_asset_payload(
    dest: &str,
    ct: &str,
    size_bytes: u64,
    transport: &str,
    sha256: &str,
) -> Value {
    let acquisition = if transport == "browser_authenticated" {
        "through the authenticated browser session into server staging"
    } else {
        "directly into server staging"
    };
    let ct_lower = ct.to_lowercase();
    let reader = if ct_lower.starts_with("video/") {
        format!(
            "Watch it with inspect_video(path=\"{dest}\") — timestamped key frames plus the audio transcript."
        )
    } else if ct_lower.starts_with("audio/") {
        format!(
            "Listen to it with inspect_video(path=\"{dest}\") — probe facts plus the transcript."
        )
    } else {
        format!(
            "Read it with read_files(path=\"{dest}\") — read_files handles images, PDFs and Office documents natively."
        )
    };
    let ct_label = if ct.is_empty() { "unknown type" } else { ct };
    let note = format!(
        "[fetch_url] This URL is a file asset ({ct_label}, {} bytes), not a readable web page. \
         It was transferred {acquisition}:\n\n  {dest}\n\n{reader}",
        format_commas_u64(size_bytes)
    );
    let filtered_chars = note.chars().count();
    json!({
        "page_content": note,
        "raw_chars": size_bytes,
        "filtered_chars": filtered_chars,
        "saved_path": dest,
        "is_asset": true,
        "location": "server_staging",
        "transport": transport,
        "sha256": sha256,
        "size_bytes": size_bytes,
    })
}

pub fn classify_download_exception(
    exc_kind: &str,
    exc_code: &str,
    detail: &str,
    direct_error: &str,
    withheld_action: &str,
) -> Value {
    let (code, retryable, next_action): (String, bool, String) = match exc_kind {
        "browser_file_transfer" => {
            let retryable = matches!(
                exc_code,
                "browser_file_transfer_offline"
                    | "browser_file_transfer_unbound"
                    | "browser_file_transfer_command_failed"
                    | "browser_file_transfer_timeout"
                    | "browser_file_transfer_capacity"
                    | "browser_file_transfer_owner_capacity"
                    | "browser_file_transfer_staging_capacity"
                    | "browser_file_transfer_disk_headroom"
                    | "browser_file_transfer_storage_error"
                    | "browser_file_transfer_invalid_receipt"
            );
            let action = match exc_code {
                "browser_file_transfer_offline" | "browser_file_transfer_unbound" => {
                    "Connect/reload the served browser extension 5.4 or newer and retry browser_download_url_to_server with the same URL.".to_string()
                }
                "browser_file_transfer_too_large" => {
                    "Stop: this file exceeds the supported 500 MiB download ceiling.".to_string()
                }
                "browser_file_transfer_timeout" => {
                    "Check the reported transfer stage, source site responsiveness, and selected browser-to-Tofu connection before retrying; do not repeat the unchanged stalled transfer.".to_string()
                }
                "browser_file_transfer_aborted" => {
                    "Reload the current browser extension served by this Tofu instance for transfer-stage diagnostics, and check the source site and browser-to-Tofu connection before retrying.".to_string()
                }
                "owner_browser_withheld" => withheld_action.to_string(),
                _ => "Retry once; report the browser file-transfer failure if it repeats."
                    .to_string(),
            };
            (exc_code.to_string(), retryable, action)
        }
        "browser_protocol" => (
            "browser_extension_upgrade_required".to_string(),
            false,
            "Install/reload the browser extension served by this Tofu instance (5.4 or newer), reconnect it, then retry.".to_string(),
        ),
        "browser_access_denied" => (
            "browser_access_denied".to_string(),
            false,
            "Grant read access for this site to the selected browser, then retry.".to_string(),
        ),
        _ => (
            "server_download_failed".to_string(),
            false,
            "Report the download transport failure without trying cookie replay or curl."
                .to_string(),
        ),
    };
    let full_detail = if !direct_error.is_empty() {
        format!("server transport: {direct_error}; browser transport: {detail}")
    } else if detail.is_empty() {
        "Neither server HTTP nor the selected browser could fetch the file.".to_string()
    } else {
        detail.to_string()
    };
    json!({
        "code": code,
        "message": full_detail,
        "retryable": retryable,
        "next_action": next_action,
    })
}

pub fn build_fetch_soft_block_result(target_url: &str, is_pdf: bool, raw_chars: usize) -> Value {
    let host = Url::parse(target_url)
        .ok()
        .and_then(|u| u.host_str().map(ToString::to_string))
        .unwrap_or_else(|| "[unknown-host]".to_string());
    let error_msg = format!(
        "Host {host} is unreachable from this deployment: it answered HTTP 200 with an \
         \"unavailable in your region\" page instead of the document. This is a HOST-level block \
         — do not retry this URL or any other path on {host}. Try a different source."
    );
    json!({
        "host": host,
        "result": {
            "url": target_url,
            "page_content": Value::Null,
            "is_pdf": is_pdf,
            "raw_chars": raw_chars,
            "filtered_chars": 0,
            "error_msg": error_msg,
            "saved_path": Value::Null,
            "is_asset": false,
            "reason": "soft_blocked",
        }
    })
}

pub fn normalize_search_depth(value: &Value) -> &'static str {
    match s(Some(value)).trim().to_lowercase().as_str() {
        "scan" => "scan",
        "deep" => "deep",
        _ => "standard",
    }
}

#[allow(clippy::too_many_arguments)]
pub fn classify_search_batch_progress(
    index: usize,
    query: &str,
    ok_in: bool,
    aborted: bool,
    diagnostic: &Value,
    refusal: &str,
    done: usize,
    total: usize,
) -> Value {
    const FAILURE_REASONS: &[&str] = &[
        "network_error",
        "partial_network_error",
        "deadline",
        "no_usable_evidence",
        "unrelated_serp",
        "query_too_long",
        "empty_query",
        "invalid_query",
        "cancelled",
        "search_failed",
    ];
    let mut ok = ok_in;
    let mut reason: Option<String> = if !refusal.is_empty() {
        ok = false;
        Some(refusal.to_string())
    } else if !ok {
        Some(
            if aborted {
                "cancelled"
            } else {
                "search_failed"
            }
            .to_string(),
        )
    } else if let Some(diag) = diagnostic.as_object() {
        match diag.get("reason") {
            None | Some(Value::Null) => Some(String::new()),
            Some(Value::String(r)) => {
                let mut r_str = r.clone();
                if r_str == "no_matches" && truthy(diag.get("engine_errors")) {
                    r_str = "partial_network_error".to_string();
                }
                if !r_str.is_empty() && r_str != "no_matches" {
                    ok = false;
                }
                Some(r_str)
            }
            Some(_) => {
                ok = false;
                None
            }
        }
    } else {
        Some(String::new())
    };
    let final_reason = match reason.take() {
        None => {
            ok = false;
            "search_failed".to_string()
        }
        Some(r) => {
            if !r.is_empty() && r != "no_matches" && !FAILURE_REASONS.contains(&r.as_str()) {
                "search_failed".to_string()
            } else {
                r
            }
        }
    };
    let mut detail = format!("{done}/{total} · [item {}] {query}", index + 1);
    if !final_reason.is_empty() {
        detail.push_str(&format!(" ({final_reason})"));
    }
    json!({"ok": ok, "reason": final_reason, "detail": detail})
}

pub fn prepare_web_search_batch(
    queries: &[Value],
    freshness: &str,
    batch_vertical: &str,
    batch_depth: &str,
    max_query_chars: usize,
) -> Value {
    let mut specs = Vec::with_capacity(queries.len());
    for (index, spec) in queries.iter().enumerate() {
        let (query_val, item_freshness, vertical, item_depth) = if let Some(obj) = spec.as_object()
        {
            let f = {
                let v = s(obj.get("freshness"));
                if v.is_empty() {
                    freshness.to_string()
                } else {
                    v
                }
            };
            let vert = {
                let v = s(obj.get("vertical"));
                if v.is_empty() {
                    batch_vertical.to_string()
                } else {
                    v
                }
            };
            let d_val = obj.get("depth").filter(|v| truthy(Some(v)));
            let d = match d_val {
                Some(v) => normalize_search_depth(v),
                None => normalize_search_depth(&Value::String(batch_depth.to_string())),
            };
            (obj.get("query"), f, vert, d)
        } else {
            (
                Some(spec),
                freshness.to_string(),
                batch_vertical.to_string(),
                normalize_search_depth(&Value::String(batch_depth.to_string())),
            )
        };
        let (original_query, query, mut code) = match query_val {
            Some(Value::String(st)) => {
                let trimmed = st.trim().to_string();
                let c = if trimmed.is_empty() {
                    "empty_query"
                } else {
                    ""
                };
                (st.clone(), trimmed, c.to_string())
            }
            _ => (String::new(), String::new(), "invalid_query".to_string()),
        };
        let refusal = if !code.is_empty() {
            "Error: web_search requires a non-empty query string.".to_string()
        } else {
            oversized_query_refusal(&query, max_query_chars)
        };
        if !refusal.is_empty() && code.is_empty() {
            code = "query_too_long".to_string();
        }
        specs.push(json!([
            index,
            query,
            item_freshness,
            vertical,
            code,
            refusal,
            original_query,
            item_depth
        ]));
    }
    Value::Array(specs)
}

pub fn normalize_fetch_batch_urls(urls_specs: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    for spec in urls_specs {
        if let Some(obj) = spec.as_object() {
            if let Some(u) = obj.get("url").and_then(Value::as_str) {
                if !u.is_empty() {
                    out.push(u.to_string());
                }
            }
        } else if let Some(st) = spec.as_str() {
            let trimmed = st.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        }
    }
    out
}

pub fn validate_fetch_url_arg(target_url: &str) -> Value {
    let trimmed = target_url.trim();
    if trimmed.is_empty() {
        return json!({
            "valid": false,
            "kind": "empty",
            "tool_content": "Error: fetch_url requires a non-empty \"url\" (or a \"urls\" array with at least one entry). No URL was provided, so nothing was fetched. Pass the page URL you want to read.",
            "dr": {
                "title": "No URL provided",
                "snippet": "fetch_url was called without a url — nothing to fetch",
                "url": "",
                "source": "N/A",
                "fetched": false,
                "fetchedChars": 0,
            },
            "query_override": "fetch_url",
        });
    }
    let scheme = Url::parse(trimmed)
        .ok()
        .map(|u| u.scheme().to_lowercase())
        .unwrap_or_default();
    if !scheme.is_empty() && scheme != "http" && scheme != "https" {
        let local_path = if scheme == "file" {
            trimmed
                .split_once("file://")
                .map(|(_, rest)| rest)
                .unwrap_or(trimmed)
        } else {
            trimmed
        };
        return json!({
            "valid": false,
            "kind": "non_http",
            "scheme": scheme,
            "tool_content": format!(
                "fetch_url only supports http:// and https:// URLs (got {scheme}://). \
                 For local files, use read_files with path=\"{local_path}\" \
                 (read_files supports both project-relative and absolute paths)."
            ),
            "dr": {
                "title": format!("Rejected: {scheme}:// scheme"),
                "snippet": "Use read_files for local paths",
                "url": trimmed,
                "source": "N/A",
                "fetched": false,
                "fetchedChars": 0,
            },
            "query_override": format!("📄 {trimmed}"),
        });
    }
    json!({"valid": true, "url": trimmed})
}

pub fn build_download_receipt_payload(result: &Value, hostname: &str) -> Value {
    let size_bytes = result
        .get("size_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let saved_path = s(result.get("saved_path"));
    let sha256 = s(result.get("sha256"));
    let content_type = s(result.get("content_type"));
    let transport = s(result.get("transport"));
    let mut receipt = Map::new();
    receipt.insert("contentType".to_string(), Value::String(content_type));
    receipt.insert(
        "location".to_string(),
        Value::String("server_staging".to_string()),
    );
    receipt.insert(
        "nextAction".to_string(),
        Value::String(
            "If the user named a final destination, perform a separate authorized filesystem copy/move and verify that destination.".to_string(),
        ),
    );
    receipt.insert("path".to_string(), Value::String(saved_path.clone()));
    receipt.insert("sha256".to_string(), Value::String(sha256.clone()));
    receipt.insert("sizeBytes".to_string(), json!(size_bytes));
    receipt.insert("temporary".to_string(), Value::Bool(true));
    receipt.insert("transport".to_string(), Value::String(transport.clone()));
    let tool_content = serde_json::to_string(&Value::Object(receipt)).unwrap_or_default();
    let dr = json!({
        "title": "File downloaded to server staging",
        "snippet": format!("{} bytes via {transport}\n{saved_path}", format_commas_u64(size_bytes)),
        "url": "",
        "source": "Server staging",
        "fetched": true,
        "fetchedChars": size_bytes,
        "savedPath": saved_path,
        "location": "server_staging",
        "sha256": sha256,
        "badge": "server staged",
    });
    json!({
        "tool_content": tool_content,
        "dr": dr,
        "query_override": format!("⬇ {hostname}"),
    })
}

// ── Memory handler formatting & validation ──────────────────────────────────

pub fn memory_format_create_outcome(
    kind: &str,
    fn_args: &Value,
    mem: &Value,
    repeat_of: &str,
    matches_text: &str,
    record_as_new: &str,
) -> Value {
    match kind {
        "check_repeats" => {
            let name = {
                let n = s(fn_args.get("name"));
                if fn_args.get("name").is_none() {
                    "?".to_string()
                } else {
                    n
                }
            };
            let content = format!(
                "Nothing saved yet: existing lessons match this one. Decide, then call \
                 create_memory again with the same fields plus repeat_of: \"{record_as_new}\" \
                 if none describes this problem, or the id of the lesson whose mistake happened \
                 again (your complete text becomes its new version and its repeat count rises). \
                 To only fix a lesson without a repeat, use update_memory.\n\n{matches_text}"
            );
            json!({"content": content, "badge": "🔎 check repeats", "title": format!("🔎 Memory: {name}")})
        }
        "repeat" => {
            let repeats = mem
                .get("recurrences")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            let mname = s(mem.get("name"));
            let mid = s(mem.get("id"));
            let mscope = s(mem.get("scope"));
            let content = format!(
                "Recorded as a repeat of {repeat_of}: its mistake has now happened {repeats} \
                 time(s) after it was recorded. Current version: **{mname}** \
                 (id: {mid}, scope: {mscope}); {repeat_of} is kept as superseded history."
            );
            json!({"content": content, "badge": "🔁 repeat", "title": format!("🔁 Memory: {mname}")})
        }
        _ => {
            let mname = s(mem.get("name"));
            let mid = s(mem.get("id"));
            let mscope = s(mem.get("scope"));
            let arg_name = if fn_args.get("name").is_none() {
                "?".to_string()
            } else {
                s(fn_args.get("name"))
            };
            let content = format!(
                "Memory created: **{mname}** (id: {mid}, scope: {mscope})\n\n\
                 This memory will be available in future conversations when Memory mode is enabled."
            );
            json!({"content": content, "badge": "💡 saved", "title": format!("💡 Memory: {arg_name}")})
        }
    }
}

pub fn memory_format_update_outcome(kind: &str, sid: &str, mem: &Value) -> Value {
    match kind {
        "not_found" => {
            json!({"content": format!("Memory not found: {sid}"), "badge": "❌ not found", "title": format!("✏️ Memory: {sid}")})
        }
        "superseded" => {
            let name = s(mem.get("name"));
            let id = s(mem.get("id"));
            let content = format!(
                "Correction saved as a new version: **{name}** (id: {id}). {sid} is kept as \
                 superseded history and is no longer injected; use the new id from now on."
            );
            json!({"content": content, "badge": "✏️ new version", "title": format!("✏️ Memory: {name}")})
        }
        _ => {
            let name = s(mem.get("name"));
            let id = s(mem.get("id"));
            let status_raw = s(mem.get("status"));
            let status = if status_raw.is_empty() {
                "active"
            } else {
                status_raw.as_str()
            };
            let suffix = if status == "active" {
                String::new()
            } else {
                format!("; status: {status}, no longer injected")
            };
            json!({
                "content": format!("Memory updated: **{name}** (id: {id}{suffix})"),
                "badge": "✏️ updated",
                "title": format!("✏️ Memory: {name}"),
            })
        }
    }
}

pub fn memory_format_merge_outcome(fn_args: &Value, result: &Value) -> Value {
    let merged = result.get("merged_memory").unwrap_or(&Value::Null);
    let mname = s(merged.get("name"));
    let mid = s(merged.get("id"));
    let mscope = s(merged.get("scope"));
    let n_del = result
        .get("deleted_ids")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let failed: Vec<String> = result
        .get("failed_ids")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|v| s(Some(v))).collect())
        .unwrap_or_default();
    let mut content = format!("Merged {n_del} memories → **{mname}** (id: {mid}, scope: {mscope})");
    if !failed.is_empty() {
        content.push_str(&format!(
            "\n\n⚠️ {} source memory(ies) could NOT be deleted and remain as duplicates of the \
             merged memory: {}. Delete them manually if the merge should replace them.",
            failed.len(),
            failed.join(", ")
        ));
    }
    let badge = if failed.is_empty() {
        format!("🔀 merged {n_del}")
    } else {
        format!("🔀 merged {n_del} ({} kept)", failed.len())
    };
    let arg_name = if fn_args.get("name").is_none() {
        "?".to_string()
    } else {
        s(fn_args.get("name"))
    };
    json!({"content": content, "badge": badge, "title": format!("🔀 Merge → {arg_name}")})
}

pub fn is_error_result_text(text: &str, mcp_only: bool) -> bool {
    if mcp_only {
        return text.starts_with('❌')
            || text.starts_with("MCP Error")
            || text.starts_with("MCP tool error")
            || text.starts_with("MCP server not connected");
    }
    let head: String = text.trim_start().chars().take(40).collect();
    const PREFIXES: &[&str] = &[
        "❌",
        "Error",
        "MCP Error",
        "MCP tool error",
        "MCP server not connected",
        "Desktop Agent Error",
        "Failed",
    ];
    PREFIXES.iter().any(|p| head.starts_with(p))
}

pub fn extract_lead_refusal(
    tool_content: &str,
    task_id: &str,
    conv_id: &str,
    turn_id: &str,
    fn_name: &str,
) -> Value {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(tool_content) else {
        return Value::Null;
    };
    let Some(Value::String(err)) = map.get("error") else {
        return Value::Null;
    };
    json!({
        "task": task_id,
        "conv": conv_id,
        "turn": turn_id,
        "tool": fn_name,
        "code": s(map.get("code")),
        "error": err,
    })
}

// ── RPC entry points ────────────────────────────────────────────────────────

pub fn rpc_is_textual_content_type(payload: &Value) -> Result<Value, RpcError> {
    Ok(Value::Bool(is_textual_content_type(&s(payload.get("ct")))))
}

pub fn rpc_looks_soft_blocked(payload: &Value) -> Result<Value, RpcError> {
    Ok(Value::Bool(looks_soft_blocked(&s(payload.get("text")))))
}

pub fn rpc_looks_like_html_download(payload: &Value) -> Result<Value, RpcError> {
    Ok(Value::Bool(looks_like_html_download(
        &s(payload.get("content_type")),
        &s(payload.get("head_text")),
    )))
}

pub fn rpc_ext_for_asset(payload: &Value) -> Result<Value, RpcError> {
    Ok(Value::String(ext_for_asset(
        &s(payload.get("target_url")),
        &s(payload.get("content_type")),
        &s(payload.get("guessed_ext")),
    )))
}

pub fn rpc_safe_filename(payload: &Value) -> Result<Value, RpcError> {
    Ok(Value::String(safe_filename(
        &s(payload.get("target_url")),
        &s(payload.get("ext")),
    )))
}

pub fn rpc_build_staged_asset_payload(payload: &Value) -> Result<Value, RpcError> {
    Ok(build_staged_asset_payload(
        &s(payload.get("dest")),
        &s(payload.get("ct")),
        payload
            .get("size_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        &s(payload.get("transport")),
        &s(payload.get("sha256")),
    ))
}

pub fn rpc_classify_download_exception(payload: &Value) -> Result<Value, RpcError> {
    Ok(classify_download_exception(
        &s(payload.get("exc_kind")),
        &s(payload.get("exc_code")),
        &s(payload.get("detail")),
        &s(payload.get("direct_error")),
        &s(payload.get("withheld_action")),
    ))
}

pub fn rpc_build_fetch_soft_block_result(payload: &Value) -> Result<Value, RpcError> {
    Ok(build_fetch_soft_block_result(
        &s(payload.get("target_url")),
        truthy(payload.get("is_pdf")),
        payload
            .get("raw_chars")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize,
    ))
}

pub fn rpc_normalize_search_depth(payload: &Value) -> Result<Value, RpcError> {
    Ok(Value::String(
        normalize_search_depth(payload.get("value").unwrap_or(&Value::Null)).to_string(),
    ))
}

pub fn rpc_classify_search_batch_progress(payload: &Value) -> Result<Value, RpcError> {
    Ok(classify_search_batch_progress(
        payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize,
        &s(payload.get("query")),
        truthy(payload.get("ok")),
        truthy(payload.get("aborted")),
        payload.get("diagnostic").unwrap_or(&Value::Null),
        &s(payload.get("refusal")),
        payload.get("done").and_then(Value::as_u64).unwrap_or(0) as usize,
        payload.get("total").and_then(Value::as_u64).unwrap_or(0) as usize,
    ))
}

pub fn rpc_prepare_web_search_batch(payload: &Value) -> Result<Value, RpcError> {
    let queries = payload
        .get("queries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let max_query_chars = payload
        .get("max_query_chars")
        .and_then(Value::as_u64)
        .unwrap_or(500) as usize;
    Ok(prepare_web_search_batch(
        &queries,
        &s(payload.get("freshness")),
        &s(payload.get("batch_vertical")),
        &s(payload.get("batch_depth")),
        max_query_chars,
    ))
}

pub fn rpc_normalize_fetch_batch_urls(payload: &Value) -> Result<Value, RpcError> {
    let specs = payload
        .get("urls_specs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(json!(normalize_fetch_batch_urls(&specs)))
}

pub fn rpc_validate_fetch_url_arg(payload: &Value) -> Result<Value, RpcError> {
    Ok(validate_fetch_url_arg(&s(payload.get("target_url"))))
}

pub fn rpc_build_download_receipt_payload(payload: &Value) -> Result<Value, RpcError> {
    Ok(build_download_receipt_payload(
        payload.get("result").unwrap_or(&Value::Null),
        &s(payload.get("hostname")),
    ))
}

pub fn rpc_memory_format_create_outcome(payload: &Value) -> Result<Value, RpcError> {
    Ok(memory_format_create_outcome(
        &s(payload.get("kind")),
        payload.get("fn_args").unwrap_or(&Value::Null),
        payload.get("mem").unwrap_or(&Value::Null),
        &s(payload.get("repeat_of")),
        &s(payload.get("matches_text")),
        &s(payload.get("record_as_new")),
    ))
}

pub fn rpc_memory_format_update_outcome(payload: &Value) -> Result<Value, RpcError> {
    Ok(memory_format_update_outcome(
        &s(payload.get("kind")),
        &s(payload.get("sid")),
        payload.get("mem").unwrap_or(&Value::Null),
    ))
}

pub fn rpc_memory_format_merge_outcome(payload: &Value) -> Result<Value, RpcError> {
    Ok(memory_format_merge_outcome(
        payload.get("fn_args").unwrap_or(&Value::Null),
        payload.get("result").unwrap_or(&Value::Null),
    ))
}

pub fn rpc_is_error_result_text(payload: &Value) -> Result<Value, RpcError> {
    Ok(Value::Bool(is_error_result_text(
        &s(payload.get("text")),
        truthy(payload.get("mcp_only")),
    )))
}

pub fn rpc_extract_lead_refusal(payload: &Value) -> Result<Value, RpcError> {
    Ok(extract_lead_refusal(
        &s(payload.get("tool_content")),
        &s(payload.get("task_id")),
        &s(payload.get("conv_id")),
        &s(payload.get("turn_id")),
        &s(payload.get("fn_name")),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_matches_rfc3174() {
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            sha1_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        assert_eq!(
            sha1_hex(b"https://example.com/a.pdf"),
            "390e3cfbc9bcf3de629270549ae86bf72d6e1e7f"
        );
    }

    #[test]
    fn search_and_asset_helpers() {
        assert!(is_textual_content_type("text/html; charset=utf-8"));
        assert!(!is_textual_content_type("application/pdf"));
        assert!(looks_soft_blocked("Error: App unavailable in your area"));
        assert!(looks_like_html_download(
            "application/octet-stream",
            "  <!DOCTYPE html>"
        ));
        assert_eq!(
            ext_for_asset("https://example.com/media/blob", "image/jpeg", ".jpe"),
            ".jpg"
        );
        assert!(safe_filename("https://example.com/a/report.pdf", ".pdf").ends_with(".pdf"));
    }
}
