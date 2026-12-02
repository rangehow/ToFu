//! Native Rust handlers for mobile APK / connect pages and native client support reports
//! (mirrors `routes/api_v1/mobile.py` + `routes/api_v1/client_support.py` +
//! `lib/client_report_store.py`):
//! - `GET` / `HEAD` `/api/v4/mobile/android/apk` (raw conditional/Range APK)
//! - `GET` / `HEAD` `/api/v4/mobile/android` (raw HTML page)
//! - `GET` / `HEAD` `/api/v4/mobile/connect` (raw static HTML page)
//! - `GET` / `HEAD` `/api/v4/mobile/client-report` (owner-filtered JSONL read)
//! - `POST` `/api/v4/mobile/client-report` (bounded JSONL intake + rotation)
//!
//! Intentionally kept proxied to Python:
//! - `/api/v4/mobile/android/link` & `/api/v4/mobile/connect/link` (QR PNG encoder)
//! - `/api/v4/client/crash-report` & `/api/v4/client/browser-reports` (Watchdog wake)

use crate::auth::AuthContext;
use crate::routes::{
    attachment_content_disposition, civil_from_unix_secs, local_utc_offset_seconds, now_millis,
    optional_str, parse_json_body, query_param, random_hex, require_owner_id,
    serve_conditional_file, v4_bad_request, v4_conditional_read_response, v4_internal_error,
    v4_json_response, v4_not_found, v4_payload_too_large, v4_unauthorized, NativeRoutes,
};
use crate::{full_body, BoxBody};
use bytes::Bytes;
use http::header::{
    HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE,
    REFERRER_POLICY,
};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

const APK_MIME: &str = "application/vnd.android.package-archive";
const X_CONTENT_TYPE_OPTIONS: HeaderName = HeaderName::from_static("x-content-type-options");
const REPORT_SCHEMA: &str = "tofu.client-report/v1";
const CURRENT_NAME: &str = "client-reports.jsonl";
const MAX_BODY_BYTES: usize = 1_048_576;
const MAX_NOTE_CHARS: usize = 8_000;
const MAX_EVENTS: usize = 300;
const MAX_EVENTS_INPUT: usize = 10_000;
const MAX_WEB_CHARS: usize = 512 * 1024;
const MAX_EVENT_MSG: usize = 2_000;
const MAX_SEGMENT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SEGMENTS: usize = 8;

const EXACT_REPORT_FIELDS: &[&str] = &[
    "schema",
    "reportId",
    "createdAt",
    "note",
    "app",
    "device",
    "profile",
    "events",
    "web",
];

const PAGE_ROOT_JS: &str = r#"
  var match = location.pathname.match(/^(.*)\/api\/v(?:1|4)\/mobile\/(?:android|connect)\/?$/);
  if (!match) {
    document.getElementById('err').textContent = 'Could not determine this server address';
    return;
  }
  var root = location.origin + match[1] + '/';
"#;

const ANDROID_PAGE_SCRIPT_TAIL: &str = r#"  var err = document.getElementById('err');
  fetch(root + 'api/v4/mobile/android/link?base=' + encodeURIComponent(root),
        {headers: {'Accept': 'application/json'}, credentials: 'same-origin', redirect: 'error'})
    .then(function (r) {
      if (!r.ok) { throw new Error('Server refused the download link'); }
      return r.json();
    })
    .then(function (body) {
      var d = body && body.data ? body.data : body;
      var link = document.getElementById('link');
      link.href = d.url;
      link.textContent = d.url;
      if (d.qr) {
        var qr = document.getElementById('qr');
        qr.src = d.qr;
        qr.hidden = false;
      } else {
        err.textContent = 'QR unavailable — use the link below.';
      }
    })
    .catch(function () { err.textContent = 'Could not build the download link'; });
})();
</script>
"#;

const CONNECT_PAGE_HEAD: &str = r#"<!doctype html>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Connect a phone to this Tofu</title>
<style>
  body{font:15px/1.6 system-ui,sans-serif;margin:3em auto;max-width:28em;
       padding:0 1.2em;color:#222;text-align:center}
  h1{font-size:1.3rem}
  img{width:264px;height:264px;image-rendering:pixelated;
      background:#fff;border:1px solid #eee;border-radius:8px}
  code{background:#f3f3f3;padding:.1em .4em;border-radius:3px;
       word-break:break-all;font-size:.82rem}
  p.hint{color:#666;font-size:.85rem}
</style>
<h1>Connect a phone</h1>
<p>Open <strong>Tofu</strong> on your phone and scan this code, or tap
   <strong>Scan QR</strong> in the Android app. Review the address before saving.</p>
<img id="qr" alt="Tofu connect QR">
<p id="err" class="hint"></p>
<p class="hint">Address: <code id="u">…</code></p>
<p class="hint">Link: <code id="d">…</code></p>
<script>
(function () {
"#;

const CONNECT_PAGE_TAIL: &str = r#"  var q = root + 'api/v4/mobile/connect/link?url=' + encodeURIComponent(root);
  fetch(q, {headers: {'Accept': 'application/json'}, credentials: 'same-origin', redirect: 'error'})
    .then(function (r) {
      if (!r.ok) { throw new Error('Server refused the connection link'); }
      return r.json();
    })
    .then(function (body) {
      var d = body && body.data ? body.data : body;
      if (!d || !d.qr) { throw new Error('QR unavailable on this server'); }
      document.getElementById('qr').src = d.qr;
      document.getElementById('u').textContent = d.url;
      document.getElementById('d').textContent = d.deepLink;
    })
    .catch(function (e) {
      document.getElementById('err').textContent =
        'Could not build the QR: ' + e;
    });
})();
</script>
"#;

enum MobileRoute {
    AndroidApk,
    AndroidPage,
    ConnectPage,
    ClientReportList,
    ClientReportPost,
}

fn match_route(method: &Method, path: &str) -> Option<MobileRoute> {
    match (method, path) {
        (&Method::GET | &Method::HEAD, "/api/v4/mobile/android/apk") => {
            Some(MobileRoute::AndroidApk)
        }
        (&Method::GET | &Method::HEAD, "/api/v4/mobile/android") => Some(MobileRoute::AndroidPage),
        (&Method::GET | &Method::HEAD, "/api/v4/mobile/connect") => Some(MobileRoute::ConnectPage),
        (&Method::GET | &Method::HEAD, "/api/v4/mobile/client-report") => {
            Some(MobileRoute::ClientReportList)
        }
        (&Method::POST, "/api/v4/mobile/client-report") => Some(MobileRoute::ClientReportPost),
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST && path == "/api/v4/mobile/client-report"
}

fn apk_path(routes: &NativeRoutes) -> PathBuf {
    if let Ok(explicit) = std::env::var("TOFU_ANDROID_APK_PATH") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    routes
        .project_root()
        .join("android")
        .join("app")
        .join("build")
        .join("outputs")
        .join("apk")
        .join("release")
        .join("app-release.apk")
}

fn report_store_dir(routes: &NativeRoutes) -> PathBuf {
    if let Ok(explicit) = std::env::var("TOFU_CLIENT_REPORTS_DIR") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            let _ = std::fs::create_dir_all(&p);
            return p;
        }
    }
    let p = routes.data_dir().join("client_reports");
    let _ = std::fs::create_dir_all(&p);
    p
}

fn report_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn html_response(method: &Method, html: String) -> Response<BoxBody> {
    let bytes = html.into_bytes();
    let len = bytes.len();
    let body = if *method == Method::HEAD {
        full_body(Bytes::new())
    } else {
        full_body(Bytes::from(bytes))
    };
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from(len));
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    response
        .headers_mut()
        .insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    response
}

fn clip_chars(s: &str, max_chars: usize) -> (String, bool) {
    let count = s.chars().count();
    if count <= max_chars {
        (s.to_owned(), false)
    } else {
        (s.chars().take(max_chars).collect(), true)
    }
}

fn optional_dict_field(
    body: &Map<String, Value>,
    field: &str,
) -> Result<Map<String, Value>, String> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(map)) => Ok(map.clone()),
        Some(_) => Err(format!("{field} must be a dict")),
    }
}

fn value_as_py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_owned(),
        Value::Bool(b) => {
            if *b {
                "True".to_owned()
            } else {
                "False".to_owned()
            }
        }
        other => other.to_string(),
    }
}

fn prune_rotated_segments(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut segments: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("client-reports.") && n.ends_with(".jsonl"))
        })
        .collect();
    segments.sort();
    if segments.len() <= MAX_SEGMENTS {
        return;
    }
    let drop_count = segments.len() - MAX_SEGMENTS;
    for stale in segments.into_iter().take(drop_count) {
        let _ = std::fs::remove_file(stale);
    }
}

fn append_report_line(dir: &Path, line: &str) -> std::io::Result<usize> {
    let bytes = line.as_bytes();
    let _guard = report_lock().lock().unwrap_or_else(|p| p.into_inner());
    std::fs::create_dir_all(dir)?;
    let path = dir.join(CURRENT_NAME);
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len().saturating_add(bytes.len() as u64) > MAX_SEGMENT_BYTES {
            let segment = dir.join(format!("client-reports.{}.jsonl", now_millis()));
            if std::fs::rename(&path, &segment).is_ok() {
                prune_rotated_segments(dir);
            }
        }
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    file.write_all(bytes)?;
    Ok(bytes.len())
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    peer_ip: Option<std::net::IpAddr>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let route = match_route(method, path)?;
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

    match route {
        MobileRoute::AndroidApk => {
            let file = apk_path(routes);
            if !file.is_file() {
                return Some(v4_not_found(
                    method,
                    "No local APK build found. Configure private release signing and run ./gradlew assembleRelease in android/ (or set TOFU_ANDROID_APK_PATH).",
                    path,
                    request_id,
                ));
            }
            let extra = [
                (
                    CONTENT_DISPOSITION,
                    attachment_content_disposition("tofu-android.apk"),
                ),
                (X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
            ];
            Some(
                serve_conditional_file(
                    method,
                    headers,
                    &file,
                    APK_MIME,
                    "private, no-store",
                    &extra,
                    "No local APK build found. Configure private release signing and run ./gradlew assembleRelease in android/ (or set TOFU_ANDROID_APK_PATH).",
                    path,
                    request_id,
                )
                .await,
            )
        }
        MobileRoute::AndroidPage => {
            let file = apk_path(routes);
            let status = if let Ok(meta) = std::fs::metadata(&file) {
                if meta.is_file() {
                    let unix_secs = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    let offset = local_utc_offset_seconds(unix_secs);
                    let dt = civil_from_unix_secs(unix_secs.saturating_add(offset), 0);
                    let built = format!(
                        "{:04}-{:02}-{:02} {:02}:{:02}",
                        dt.year, dt.month, dt.day, dt.hour, dt.minute
                    );
                    let mib = (meta.len() as f64) / (1024.0 * 1024.0);
                    format!("APK ready — {mib:.1} MiB, built {built}")
                } else {
                    "No local build yet — configure private release signing, then run <code>./gradlew assembleRelease</code> in android/.".to_owned()
                }
            } else {
                "No local build yet — configure private release signing, then run <code>./gradlew assembleRelease</code> in android/.".to_owned()
            };
            let html = format!(
                "<!doctype html><meta charset=\"utf-8\">\
                 <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
                 <title>Tofu Android — local install</title>\
                 <style>body{{font:15px/1.6 system-ui,sans-serif;margin:3em auto;\
                 max-width:26em;padding:0 1.2em;color:#222;text-align:center}}\
                 h1{{font-size:1.3rem}}code{{background:#f3f3f3;padding:.1em .4em;\
                 border-radius:3px;word-break:break-all}}\
                 a{{overflow-wrap:anywhere}}\
                 p.hint{{color:#666;font-size:.85rem}}</style>\
                 <h1>Tofu Android — local build</h1>\
                 <p>{status}</p>\
                 <img id=\"qr\" width=\"264\" height=\"264\" alt=\"APK download QR\" hidden>\
                 <p id=\"err\" class=\"hint\"></p>\
                 <p class=\"hint\">Use a network that reaches this server and sign in independently.<br>\
                 <a id=\"link\"></a></p><script>\n(function () {{\n{PAGE_ROOT_JS}{ANDROID_PAGE_SCRIPT_TAIL}"
            );
            Some(html_response(method, html))
        }
        MobileRoute::ConnectPage => {
            let html = format!("{CONNECT_PAGE_HEAD}{PAGE_ROOT_JS}{CONNECT_PAGE_TAIL}");
            Some(html_response(method, html))
        }
        MobileRoute::ClientReportList => {
            let limit: usize = match query_param(query, "limit").filter(|s| !s.is_empty()) {
                None => 20,
                Some(raw) => match raw.trim().parse::<i64>() {
                    Ok(n) if n >= 1 => (n.min(200)) as usize,
                    Ok(_) => {
                        return Some(v4_bad_request(
                            method,
                            "limit must be >= 1",
                            path,
                            request_id,
                        ));
                    }
                    Err(_) => {
                        return Some(v4_bad_request(
                            method,
                            "limit must be an integer",
                            path,
                            request_id,
                        ));
                    }
                },
            };
            let dir = report_store_dir(routes);
            let file_path = dir.join(CURRENT_NAME);
            let path_display = file_path.to_string_lossy().into_owned();
            let reports = tokio::task::spawn_blocking(move || {
                let Ok(text) = std::fs::read_to_string(&file_path) else {
                    return Vec::new();
                };
                let mut records: Vec<Value> = Vec::new();
                for line in text.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) else {
                        continue;
                    };
                    let visible = match obj.get("owner") {
                        None => true,
                        Some(Value::Number(n)) => n.as_i64() == Some(owner_id),
                        _ => false,
                    };
                    if visible {
                        records.push(Value::Object(obj));
                    }
                }
                let start = records.len().saturating_sub(limit);
                let mut tail = records.split_off(start);
                tail.reverse();
                tail
            })
            .await
            .unwrap_or_default();
            let count = reports.len();
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "reports": reports,
                    "count": count,
                    "path": path_display,
                }),
                request_id,
            ))
        }
        MobileRoute::ClientReportPost => {
            if body.len() > MAX_BODY_BYTES {
                return Some(v4_payload_too_large(
                    method,
                    MAX_BODY_BYTES,
                    path,
                    request_id,
                ));
            }
            let parsed =
                match parse_json_body(body, headers, false, true, Some(EXACT_REPORT_FIELDS)) {
                    Ok(map) => map,
                    Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
                };
            if parsed.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "empty report body",
                    path,
                    request_id,
                ));
            }
            let schema = match optional_str(&parsed, "schema", "", Some(64)) {
                Ok(s) if !s.is_empty() => s,
                Ok(_) => REPORT_SCHEMA.to_owned(),
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let mut report_id = match optional_str(&parsed, "reportId", "", Some(80)) {
                Ok(s) => s,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            if report_id.is_empty() {
                report_id = random_hex(6).unwrap_or_else(|_| format!("{}", now_millis()));
            }
            let client_created_at = match optional_str(&parsed, "createdAt", "", Some(40)) {
                Ok(s) => s,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let note_raw = match optional_str(&parsed, "note", "", None) {
                Ok(s) => s,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let web_raw = match optional_str(&parsed, "web", "", None) {
                Ok(s) => s,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let app = match optional_dict_field(&parsed, "app") {
                Ok(m) => m,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let device = match optional_dict_field(&parsed, "device") {
                Ok(m) => m,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let profile = match optional_dict_field(&parsed, "profile") {
                Ok(m) => m,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let raw_events: Vec<Map<String, Value>> = match parsed.get("events") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(arr)) => {
                    if arr.len() > MAX_EVENTS_INPUT {
                        return Some(v4_bad_request(
                            method,
                            &format!("events too long (max {MAX_EVENTS_INPUT} items)"),
                            path,
                            request_id,
                        ));
                    }
                    let mut list = Vec::with_capacity(arr.len());
                    for (idx, item) in arr.iter().enumerate() {
                        let Some(obj) = item.as_object() else {
                            return Some(v4_bad_request(
                                method,
                                &format!("events[{idx}] must be a dict"),
                                path,
                                request_id,
                            ));
                        };
                        list.push(obj.clone());
                    }
                    list
                }
                Some(_) => {
                    return Some(v4_bad_request(
                        method,
                        "events must be a list",
                        path,
                        request_id,
                    ));
                }
            };

            let (note, note_cut) = clip_chars(&note_raw, MAX_NOTE_CHARS);
            let (web, web_cut) = clip_chars(&web_raw, MAX_WEB_CHARS);
            let events_cut = raw_events.len() > MAX_EVENTS;
            let event_slice = if events_cut {
                &raw_events[raw_events.len() - MAX_EVENTS..]
            } else {
                &raw_events[..]
            };
            let cleaned_events: Vec<Value> = event_slice
                .iter()
                .map(|ev| {
                    let lvl = ev
                        .get("lvl")
                        .map(value_as_py_str)
                        .unwrap_or_default()
                        .chars()
                        .take(4)
                        .collect::<String>();
                    let tag = ev
                        .get("tag")
                        .map(value_as_py_str)
                        .unwrap_or_default()
                        .chars()
                        .take(64)
                        .collect::<String>();
                    let msg = ev
                        .get("msg")
                        .map(value_as_py_str)
                        .unwrap_or_default()
                        .chars()
                        .take(MAX_EVENT_MSG)
                        .collect::<String>();
                    json!({
                        "t": ev.get("t").cloned().unwrap_or(Value::Null),
                        "lvl": lvl,
                        "tag": tag,
                        "msg": msg,
                    })
                })
                .collect();
            let truncated = note_cut || web_cut || events_cut;

            let remote: String = peer_ip
                .map(|ip| ip.to_string())
                .unwrap_or_default()
                .chars()
                .take(64)
                .collect();
            let record = json!({
                "schema": schema,
                "reportId": report_id,
                "clientCreatedAt": client_created_at,
                "receivedAt": now_millis(),
                "note": note,
                "app": Value::Object(app),
                "device": Value::Object(device),
                "profile": Value::Object(profile),
                "events": cleaned_events,
                "web": web,
                "truncated": truncated,
                "remote": remote,
            });
            let mut line = serde_json::to_string(&record).unwrap_or_else(|_| "{}".to_owned());
            line.push('\n');
            let dir = report_store_dir(routes);
            let stored =
                match tokio::task::spawn_blocking(move || append_report_line(&dir, &line)).await {
                    Ok(Ok(n)) => n,
                    _ => {
                        return Some(v4_internal_error(
                            method,
                            "Failed to store client report",
                            path,
                            request_id,
                        ));
                    }
                };
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "reportId": report_id,
                    "stored": stored,
                    "truncated": truncated,
                }),
                request_id,
            ))
        }
    }
}
