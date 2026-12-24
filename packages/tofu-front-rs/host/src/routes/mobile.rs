//! Native Rust handlers for mobile APK / connect pages, link/QR builders,
//! and native client support reports
//! (mirrors `packages/tofu-front-rs/host/src/routes` + `packages/tofu-front-rs/host/src/routes` +
//! `packages/tofu-front-rs/host/src/routes/client_support.rs` + `lib/mobile_distribution/` + `packages/tofu-core-utils/src`):
//! - `GET` / `HEAD` `/api/v4/mobile/android/apk` (raw conditional/Range APK)
//! - `GET` / `HEAD` `/api/v4/mobile/android/link` (credential-free URL + pure-Rust QR PNG)
//! - `GET` / `HEAD` `/api/v4/mobile/android` (raw HTML page)
//! - `GET` / `HEAD` `/api/v4/mobile/connect/link` (`tofu://connect` deep link + pure-Rust QR PNG)
//! - `GET` / `HEAD` `/api/v4/mobile/connect` (raw static HTML page)
//! - `GET` / `HEAD` `/api/v4/mobile/client-report` (owner-filtered JSONL read)
//! - `POST` `/api/v4/mobile/client-report` (bounded JSONL intake + rotation)

use crate::auth::{AuthContext, ADMIN_SCOPE, MOBILE_APK_SCOPE};
use crate::routes::database_panel::{
    open_regular_nofollow, read_regular_nofollow_to_string_bounded,
};
use crate::routes::{
    attachment_content_disposition, civil_from_unix_secs, local_utc_offset_seconds, now_millis,
    now_seconds, optional_str, parse_json_body, query_param, random_hex, require_owner_id,
    serve_conditional_file, sha256_hex, tenant_id_str, v4_bad_request,
    v4_conditional_read_response, v4_forbidden, v4_internal_error, v4_json_response,
    v4_json_response_with_headers, v4_not_found, v4_payload_too_large, v4_unauthorized,
    NativeRoutes,
};
use crate::{full_body, BoxBody};
use bytes::Bytes;
use http::header::{
    HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE,
    REFERRER_POLICY,
};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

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
    "truncated",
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
      if (!d || !d.available || !d.url) {
        err.textContent = 'APK unavailable. Open this server in your phone browser.';
        return;
      }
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
    AndroidLink,
    AndroidPage,
    ConnectLink,
    ConnectPage,
    ClientReportList,
    ClientReportPost,
}

fn match_route(method: &Method, path: &str) -> Option<MobileRoute> {
    match (method, path) {
        (&Method::GET | &Method::HEAD, "/api/v4/mobile/android/apk") => {
            Some(MobileRoute::AndroidApk)
        }
        (&Method::GET | &Method::HEAD, "/api/v4/mobile/android/link") => {
            Some(MobileRoute::AndroidLink)
        }
        (&Method::GET | &Method::HEAD, "/api/v4/mobile/android") => Some(MobileRoute::AndroidPage),
        (&Method::GET | &Method::HEAD, "/api/v4/mobile/connect/link") => {
            Some(MobileRoute::ConnectLink)
        }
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

const APK_DOWNLOAD_TOKEN_TTL_SECS: f64 = 3600.0;

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Reject empty files and e.g. HTML error pages before advertising the APK or
/// issuing a download credential. Signing and manifest checks belong to publication.
async fn local_apk(routes: &NativeRoutes) -> Option<(PathBuf, std::fs::Metadata, bool)> {
    let explicit = env_non_empty("TOFU_ANDROID_APK_PATH");
    let path = explicit.as_ref().map(PathBuf::from).unwrap_or_else(|| {
        routes
            .project_root()
            .join("android")
            .join("app")
            .join("build")
            .join("outputs")
            .join("apk")
            .join("release")
            .join("app-release.apk")
    });
    let probe_path = path.clone();
    let meta = crate::spawn_blocking(move || {
        use std::io::Read;
        let mut file = open_regular_nofollow(&probe_path).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        let mut magic = [0; 4];
        file.read_exact(&mut magic).ok()?;
        (magic == *b"PK\x03\x04").then_some(meta)
    })
    .await
    .ok()
    .flatten()?;
    Some((path, meta, explicit.is_none()))
}

fn client_url(url: String) -> Option<String> {
    let absolute = if url.starts_with('/') && !url.starts_with("//") && !url.contains('\\') {
        format!("https://local.invalid{url}")
    } else {
        url.clone()
    };
    is_credential_free_http_url(&absolute, 2048).then_some(url)
}

fn parse_android_gradle_version_text(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("versionName") else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix('=') else {
            continue;
        };
        let rest = rest.trim();
        if let Some(quoted) = rest.strip_prefix('"') {
            if let Some(end) = quoted.find('"') {
                let ver = quoted[..end].trim();
                if !ver.is_empty() {
                    return Some(ver.to_owned());
                }
            }
        }
    }
    None
}

type GradleVersionStamp = Option<(SystemTime, u64)>;
type GradleVersionCache = Mutex<HashMap<PathBuf, (GradleVersionStamp, Option<String>)>>;

fn gradle_version_cache() -> &'static GradleVersionCache {
    static CACHE: OnceLock<GradleVersionCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

async fn parse_android_gradle_version_async(project_root: &Path) -> Option<String> {
    let gradle = project_root
        .join("android")
        .join("app")
        .join("build.gradle.kts");
    let stamp = tokio::fs::symlink_metadata(&gradle)
        .await
        .ok()
        .filter(|meta| meta.file_type().is_file())
        .and_then(|meta| Some((meta.modified().ok()?, meta.len())));
    if let Ok(guard) = gradle_version_cache().lock() {
        if let Some((cached_stamp, cached_ver)) = guard.get(&gradle) {
            if *cached_stamp == stamp {
                return cached_ver.clone();
            }
        }
    }
    let gradle_path = gradle.clone();
    let parsed = crate::spawn_blocking(move || {
        read_regular_nofollow_to_string_bounded(&gradle_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
    })
    .await
    .ok()
    .and_then(Result::ok)
    .and_then(|raw| parse_android_gradle_version_text(&raw));
    if let Ok(mut guard) = gradle_version_cache().lock() {
        guard.insert(gradle, (stamp, parsed.clone()));
    }
    parsed
}

/// Discover optional client-download fields exposed on `GET /api/health`
/// (`mobile_client_url`, `mobile_client_version`, `ios_client_url`) using the
/// same APK source as `/api/v4/mobile/android*`.
pub(crate) async fn mobile_client_health_fields_async(
    routes: &NativeRoutes,
) -> (Option<String>, Option<String>, Option<String>) {
    let override_url = env_non_empty("TOFU_MOBILE_CLIENT_URL");
    let (mobile_client_url, gradle_output) = match override_url.as_deref() {
        Some(url) if url != "/api/v4/mobile/android" => (override_url.and_then(client_url), false),
        _ => match local_apk(routes).await {
            Some((_, _, gradle_output)) => {
                (Some("/api/v4/mobile/android".to_owned()), gradle_output)
            }
            None => (None, false),
        },
    };
    let mobile_client_version = match env_non_empty("TOFU_MOBILE_CLIENT_VERSION") {
        _ if mobile_client_url.is_none() => None,
        None if gradle_output => parse_android_gradle_version_async(&routes.project_root()).await,
        version => version,
    };
    let ios_client_url = env_non_empty("TOFU_IOS_CLIENT_URL").and_then(client_url);
    (mobile_client_url, mobile_client_version, ios_client_url)
}

async fn mint_apk_download_token(
    routes: &NativeRoutes,
    owner_id: i64,
    principal: Option<&AuthContext>,
) -> Option<String> {
    let ctx = principal?;
    // Only admin principals (including AuthMode::Open local admin) may mint
    // APK download tokens; narrowed download-only or scoped keys cannot.
    if !ctx.has_scope(ADMIN_SCOPE) {
        return None;
    }
    let token_rand = random_hex(16).ok()?;
    let key_rand = random_hex(8).ok()?;
    let plaintext = format!("tofu_live_{token_rand}");
    let prefix = plaintext[..12].to_owned();
    let key_id = format!("k_{key_rand}");
    let secret_hash = sha256_hex(plaintext.as_bytes());
    let now_sec = now_seconds();
    let expires_at = now_sec + APK_DOWNLOAD_TOKEN_TTL_SECS;
    let tenant_id = tenant_id_str(principal);
    let account_user_id = ctx.account_user_id.trim().to_owned();
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id));
    payload.insert("credential_id".to_owned(), Value::String(key_id.clone()));
    payload.insert("account_user_id".to_owned(), Value::String(account_user_id));
    payload.insert("prefix".to_owned(), Value::String(prefix));
    payload.insert("secret_hash".to_owned(), Value::String(secret_hash));
    payload.insert(
        "name".to_owned(),
        Value::String("Android APK download".to_owned()),
    );
    // Scoped strictly to `MOBILE_APK_SCOPE` (`"mobile:apk"`), preserved by
    // `auth::normalise_scopes` and accepted only by `GET /api/v4/mobile/android/apk`
    // under the default-deny authz boundary (403 on all other private routes,
    // `/`, and `/api/push`).
    payload.insert(
        "scopes".to_owned(),
        Value::Array(vec![Value::String(MOBILE_APK_SCOPE.to_owned())]),
    );
    payload.insert("rate_limit_rpm".to_owned(), Value::from(0));
    payload.insert("rate_limit_tpd".to_owned(), Value::from(0));
    payload.insert("created_at".to_owned(), json!(now_sec));
    payload.insert("expires_at".to_owned(), json!(expires_at));
    payload.insert(
        "metadata".to_owned(),
        json!({ "kind": "mobile_apk_download" }),
    );
    let payload = match super::credentials::operator_key_payload(routes, principal, payload) {
        Ok(payload) => payload,
        Err(err) => {
            eprintln!(
                "[mobile] mint_apk_download_token operator_key_payload failed owner_id={owner_id} key_id={key_id} code={} message={}",
                err.code, err.message
            );
            return None;
        }
    };
    match routes
        .command(
            "credential.create",
            payload,
            Some(format!("credential.create:{key_id}")),
        )
        .await
    {
        Ok(_) => Some(plaintext),
        Err(err) => {
            eprintln!(
                "[mobile] mint_apk_download_token credential.create failed owner_id={owner_id} key_id={key_id} code={} message={}",
                err.code, err.message
            );
            None
        }
    }
}

pub(crate) fn report_store_dir(routes: &NativeRoutes) -> PathBuf {
    if let Ok(explicit) = std::env::var("TOFU_CLIENT_REPORTS_DIR") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    routes.data_dir().join("client_reports")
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
    tofu_bytes_util::truncate_chars_with_flag(s, max_chars)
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

fn open_report_append_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    let file = {
        use rustix::fs::{open, Mode, OFlags};

        let fd = open(
            path,
            OFlags::CREATE
                | OFlags::WRONLY
                | OFlags::APPEND
                | OFlags::NOFOLLOW
                | OFlags::NONBLOCK
                | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|err| match err {
            rustix::io::Errno::LOOP => std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "client-reports log must not be a symlink",
            ),
            rustix::io::Errno::ISDIR | rustix::io::Errno::NXIO => std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "client-reports log must be a regular file",
            ),
            other => other.into(),
        })?;
        std::fs::File::from(fd)
    };
    #[cfg(not(unix))]
    let file = {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "client-reports log must not be a symlink",
                    ));
                }
                if !meta.file_type().is_file() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "client-reports log must be a regular file",
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(true)
            .open(path)?
    };
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "client-reports log must be a regular file",
        ));
    }
    Ok(file)
}

pub(crate) fn append_report_line(dir: &Path, line: &str) -> std::io::Result<usize> {
    let bytes = line.as_bytes();
    let _guard = report_lock().lock().unwrap_or_else(|p| p.into_inner());
    std::fs::create_dir_all(dir)?;
    let path = dir.join(CURRENT_NAME);
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if meta.file_type().is_file()
            && meta.len().saturating_add(bytes.len() as u64) > MAX_SEGMENT_BYTES
        {
            let segment = dir.join(format!("client-reports.{}.jsonl", now_millis()));
            if std::fs::rename(&path, &segment).is_ok() {
                prune_rotated_segments(dir);
            }
        }
    }
    let mut file = open_report_append_nofollow(&path)?;
    file.write_all(bytes)?;
    Ok(bytes.len())
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    peer_ip: Option<std::net::IpAddr>,
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, body, peer_ip, principal, request_id,
    ))
}

async fn handle_inner(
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
            if !principal.is_some_and(|ctx| ctx.has_scope(MOBILE_APK_SCOPE)) {
                return Some(v4_forbidden(
                    method,
                    "Missing required scope: mobile:apk",
                    path,
                    request_id,
                ));
            }
            let Some((file, _, _)) = local_apk(routes).await else {
                return Some(v4_not_found(
                    method,
                    "No local APK build found. Configure private release signing and run ./gradlew assembleRelease in android/ (or set TOFU_ANDROID_APK_PATH).",
                    path,
                    request_id,
                ));
            };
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
        MobileRoute::AndroidLink => {
            if !principal.is_some_and(|ctx| ctx.has_scope(ADMIN_SCOPE)) {
                return Some(v4_forbidden(
                    method,
                    "Missing required scope: admin",
                    path,
                    request_id,
                ));
            }
            let base = query_param(query, "base")
                .map(|s| s.trim().to_owned())
                .unwrap_or_default();
            let Some(root) = caller_root(&base, headers) else {
                return Some(v4_bad_request(
                    method,
                    "base must be this server's own absolute http(s) root, without credentials, query or fragment",
                    path,
                    request_id,
                ));
            };
            let Some((_, meta, _)) = local_apk(routes).await else {
                return Some(v4_json_response_with_headers(
                    method,
                    StatusCode::OK,
                    &json!({"available": false, "tokenEmbedded": false}),
                    request_id,
                    Some("private, no-store"),
                    &[(REFERRER_POLICY, HeaderValue::from_static("no-referrer"))],
                ));
            };
            let embedded_token = if *method == Method::GET {
                mint_apk_download_token(routes, owner_id, principal).await
            } else {
                None
            };
            let token_embedded = embedded_token.is_some();
            let url = match embedded_token {
                Some(tok) => format!("{root}api/v4/mobile/android/apk?token={tok}"),
                None => format!("{root}api/v4/mobile/android/apk"),
            };
            let Some(qr) = qr_png_data_uri(&url) else {
                return Some(v4_internal_error(
                    method,
                    "Failed to encode QR code",
                    path,
                    request_id,
                ));
            };
            let mod_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let payload = json!({
                "available": true, "url": url, "tokenEmbedded": token_embedded,
                "qr": qr, "sizeBytes": meta.len(), "modifiedMs": mod_ms
            });
            Some(v4_json_response_with_headers(
                method,
                StatusCode::OK,
                &payload,
                request_id,
                Some("private, no-store"),
                &[(REFERRER_POLICY, HeaderValue::from_static("no-referrer"))],
            ))
        }
        MobileRoute::ConnectLink => {
            let mut url = query_param(query, "url")
                .map(|s| s.trim().to_owned())
                .unwrap_or_default();
            if url.is_empty() {
                url = request_url_root(headers);
            }
            if !is_credential_free_http_url(&url, 2048) {
                return Some(v4_bad_request(
                    method,
                    "url must be an absolute http(s) server address without credentials",
                    path,
                    request_id,
                ));
            }
            let mut name: String = query_param(query, "name")
                .map(|s| s.trim().chars().take(64).collect())
                .unwrap_or_default();
            if name.is_empty() {
                name = url_netloc(&url).unwrap_or_default();
            }
            let deep_link = format!(
                "tofu://connect?url={}&name={}",
                pct_encode_all(&url),
                pct_encode_all(&name)
            );
            let Some(qr) = qr_png_data_uri(&deep_link) else {
                return Some(v4_internal_error(
                    method,
                    "Failed to encode QR code",
                    path,
                    request_id,
                ));
            };
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "url": url,
                    "name": name,
                    "deepLink": deep_link,
                    "qr": qr,
                }),
                request_id,
            ))
        }
        MobileRoute::AndroidPage => {
            let status = if let Some((_, meta, _)) = local_apk(routes).await {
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
                return Some(html_response(method, r#"<!doctype html><meta charset="utf-8">
                    <meta name="viewport" content="width=device-width,initial-scale=1">
                    <title>Tofu Android</title><h1>Android APK 暂不可用</h1>
                    <p>请用手机浏览器打开此服务器，或在资源中心选择「手机连接」。</p>
                    <p lang="en">APK unavailable. Open this server in a phone browser or use Mobile Connect in Resources.</p>"#.to_owned()));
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
            let reports = crate::spawn_blocking(move || {
                let Ok(text) =
                    read_regular_nofollow_to_string_bounded(&file_path, MAX_SEGMENT_BYTES as usize)
                else {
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
            let client_truncated = parsed
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let truncated = client_truncated || note_cut || web_cut || events_cut;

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
            let stored = match crate::spawn_blocking(move || append_report_line(&dir, &line)).await
            {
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

// ── Credential-free URL validation & pure-Rust QR PNG encoder ─────────

const SECRET_PARAM_NAMES: &[&str] = &[
    "token",
    "accesstoken",
    "refreshtoken",
    "idtoken",
    "apikey",
    "key",
    "secret",
    "clientsecret",
    "password",
    "passwd",
    "pwd",
    "pass",
    "authorization",
    "auth",
    "bearer",
    "credential",
    "credentials",
    "session",
    "sessionid",
    "sessiontoken",
    "cookie",
    "cookies",
    "codeserversession",
    "code",
    "oauthcode",
    "ticket",
    "signature",
    "sig",
    "ssotoken",
    "authtoken",
    "jwt",
    "samlresponse",
    "csrf",
    "authcode",
    "authorizationcode",
    "accesskey",
    "privatekey",
];

const SECRET_PARAM_SUFFIXES: &[&str] = &[
    "token",
    "password",
    "passwd",
    "secret",
    "credential",
    "credentials",
    "signature",
    "apikey",
    "session",
    "sessionid",
    "cookie",
    "cookies",
];

fn pct_decode_once(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let h1 = (b[i + 1] as char).to_digit(16);
            let h2 = (b[i + 2] as char).to_digit(16);
            if let (Some(a), Some(c)) = (h1, h2) {
                out.push(((a << 4) | c) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn has_embedded_userinfo(s: &str) -> bool {
    let norm = s.replace('\\', "/");
    let lower = norm.to_ascii_lowercase();
    let b = lower.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let mut after_prefix = None;
        for scheme in ["https:", "http:", "wss:", "ws:", "ftp:"] {
            if b[i..].starts_with(scheme.as_bytes()) {
                let mut j = i + scheme.len();
                while j < b.len() && b[j] == b'/' {
                    j += 1;
                }
                after_prefix = Some(j);
                break;
            }
        }
        if after_prefix.is_none() && b[i..].starts_with(b"//") {
            let mut j = i + 2;
            while j < b.len() && b[j] == b'/' {
                j += 1;
            }
            after_prefix = Some(j);
        }
        if let Some(mut j) = after_prefix {
            while j < b.len() && !matches!(b[j], b'/' | b'?' | b'#') {
                if b[j] == b'@' {
                    return true;
                }
                j += 1;
            }
        }
        i += 1;
    }
    false
}

fn contains_credentials(raw: &str) -> bool {
    let mut val = raw.to_owned();
    for _ in 0..5 {
        if val.chars().any(|c| (c as u32) < 32 || (c as u32) == 127) {
            return true;
        }
        if has_embedded_userinfo(&val) {
            return true;
        }
        for field in val.split(['?', '&', '#', ';']) {
            let parts: Vec<&str> = field.split('=').collect();
            let names = if parts.len() > 1 {
                &parts[..parts.len() - 1]
            } else {
                &parts[..]
            };
            for name in names {
                let norm: String = name
                    .to_ascii_lowercase()
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric())
                    .collect();
                if SECRET_PARAM_NAMES.contains(&norm.as_str())
                    || SECRET_PARAM_SUFFIXES.iter().any(|sfx| norm.ends_with(sfx))
                {
                    return true;
                }
            }
        }
        let decoded = pct_decode_once(&val);
        if decoded == val {
            return false;
        }
        val = decoded;
    }
    true
}

fn is_credential_free_http_url(raw: &str, max_len: usize) -> bool {
    let addr = raw.trim();
    if addr.is_empty() || addr.chars().count() > max_len || addr.chars().any(|c| (c as u32) < 32) {
        return false;
    }
    let Ok(parsed) = url::Url::parse(addr) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return false;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    // Also reject bare `http://@host` (empty username with `@`).
    if let Some(after_scheme) = addr.split_once("://").map(|x| x.1) {
        let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
        if authority.contains('@') || authority.contains('\\') {
            return false;
        }
    }
    if let Some(q) = parsed.query() {
        if contains_credentials(q) {
            return false;
        }
    }
    if let Some(f) = parsed.fragment() {
        if contains_credentials(f) {
            return false;
        }
    }
    true
}

fn url_netloc(raw: &str) -> Option<String> {
    let after_scheme = raw.split_once("://")?.1;
    let authority = after_scheme.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    Some(authority.to_owned())
}

fn request_host(headers: &HeaderMap) -> String {
    headers
        .get(http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

fn request_url_root(headers: &HeaderMap) -> String {
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(str::trim)
        .filter(|s| matches!(*s, "http" | "https"))
        .unwrap_or("http");
    let host = request_host(headers);
    if host.is_empty() {
        String::new()
    } else {
        format!("{scheme}://{host}/")
    }
}

fn caller_root(base: &str, headers: &HeaderMap) -> Option<String> {
    let root = if base.is_empty() {
        request_url_root(headers)
    } else {
        base.to_owned()
    };
    if !is_credential_free_http_url(&root, 2048) {
        return None;
    }
    let netloc = url_netloc(&root)?;
    let host = request_host(headers);
    if !netloc.eq_ignore_ascii_case(&host) || root.contains('?') || root.contains('#') {
        return None;
    }
    Some(format!("{}/", root.trim_end_matches('/')))
}

fn pct_encode_all(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// ── Pure-Rust QR (ISO/IEC 18004, Versions 1..=10, EC Level M, Byte Mode) ──

struct QrVersionSpec {
    version: usize,
    total_data_cw: usize,
    ec_cw_per_block: usize,
    g1_blocks: usize,
    g1_data_cw: usize,
    g2_blocks: usize,
    g2_data_cw: usize,
    align_coords: &'static [usize],
}

const QR_SPECS_M: &[QrVersionSpec] = &[
    QrVersionSpec {
        version: 1,
        total_data_cw: 16,
        ec_cw_per_block: 10,
        g1_blocks: 1,
        g1_data_cw: 16,
        g2_blocks: 0,
        g2_data_cw: 0,
        align_coords: &[],
    },
    QrVersionSpec {
        version: 2,
        total_data_cw: 28,
        ec_cw_per_block: 16,
        g1_blocks: 1,
        g1_data_cw: 28,
        g2_blocks: 0,
        g2_data_cw: 0,
        align_coords: &[6, 18],
    },
    QrVersionSpec {
        version: 3,
        total_data_cw: 44,
        ec_cw_per_block: 26,
        g1_blocks: 1,
        g1_data_cw: 44,
        g2_blocks: 0,
        g2_data_cw: 0,
        align_coords: &[6, 22],
    },
    QrVersionSpec {
        version: 4,
        total_data_cw: 64,
        ec_cw_per_block: 18,
        g1_blocks: 2,
        g1_data_cw: 32,
        g2_blocks: 0,
        g2_data_cw: 0,
        align_coords: &[6, 26],
    },
    QrVersionSpec {
        version: 5,
        total_data_cw: 86,
        ec_cw_per_block: 24,
        g1_blocks: 2,
        g1_data_cw: 43,
        g2_blocks: 0,
        g2_data_cw: 0,
        align_coords: &[6, 30],
    },
    QrVersionSpec {
        version: 6,
        total_data_cw: 108,
        ec_cw_per_block: 16,
        g1_blocks: 4,
        g1_data_cw: 27,
        g2_blocks: 0,
        g2_data_cw: 0,
        align_coords: &[6, 34],
    },
    QrVersionSpec {
        version: 7,
        total_data_cw: 124,
        ec_cw_per_block: 18,
        g1_blocks: 4,
        g1_data_cw: 31,
        g2_blocks: 0,
        g2_data_cw: 0,
        align_coords: &[6, 22, 38],
    },
    QrVersionSpec {
        version: 8,
        total_data_cw: 154,
        ec_cw_per_block: 22,
        g1_blocks: 2,
        g1_data_cw: 38,
        g2_blocks: 2,
        g2_data_cw: 39,
        align_coords: &[6, 24, 42],
    },
    QrVersionSpec {
        version: 9,
        total_data_cw: 182,
        ec_cw_per_block: 22,
        g1_blocks: 3,
        g1_data_cw: 36,
        g2_blocks: 2,
        g2_data_cw: 37,
        align_coords: &[6, 26, 46],
    },
    QrVersionSpec {
        version: 10,
        total_data_cw: 216,
        ec_cw_per_block: 26,
        g1_blocks: 4,
        g1_data_cw: 43,
        g2_blocks: 1,
        g2_data_cw: 44,
        align_coords: &[6, 28, 50],
    },
];

// Version information bitstrings for versions 7..=10 (18 bits each).
const QR_VERSION_INFO: [u32; 4] = [0x07C94, 0x085BC, 0x09A99, 0x0A4D3];

fn gf_mul(mut x: u8, mut y: u8) -> u8 {
    let mut z = 0u8;
    for _ in 0..8 {
        if (y & 1) != 0 {
            z ^= x;
        }
        let carry = (x & 0x80) != 0;
        x <<= 1;
        if carry {
            x ^= 0x1D;
        }
        y >>= 1;
    }
    z
}

fn rs_ec_codewords(data: &[u8], ec_len: usize) -> Vec<u8> {
    // Generator polynomial: prod_{i=0..ec_len} (x - alpha^i), stored without leading 1.
    let mut gen = vec![0u8; ec_len];
    gen[ec_len - 1] = 1;
    let mut root = 1u8;
    for _ in 0..ec_len {
        for j in 0..ec_len {
            gen[j] = gf_mul(gen[j], root);
            if j + 1 < ec_len {
                gen[j] ^= gen[j + 1];
            }
        }
        root = gf_mul(root, 2);
    }
    let mut rem = vec![0u8; ec_len];
    for &b in data {
        let factor = b ^ rem[0];
        rem.copy_within(1..ec_len, 0);
        rem[ec_len - 1] = 0;
        for j in 0..ec_len {
            rem[j] ^= gf_mul(gen[j], factor);
        }
    }
    rem
}

fn qr_format_bits_m(mask: usize) -> u32 {
    // EC level M = 00 in format info, followed by 3-bit mask.
    let data = mask as u32;
    let mut rem = data << 10;
    for i in (0..5).rev() {
        if ((rem >> (i + 10)) & 1) != 0 {
            rem ^= 0x537 << i;
        }
    }
    ((data << 10) | rem) ^ 0x5412
}

fn encode_qr_matrix(payload: &[u8]) -> Option<Vec<Vec<bool>>> {
    if payload.is_empty() {
        return None;
    }
    let spec = QR_SPECS_M.iter().find(|s| {
        let count_bits = if s.version <= 9 { 8 } else { 16 };
        let needed_bits = 4 + count_bits + payload.len() * 8;
        needed_bits <= s.total_data_cw * 8
    })?;

    let mut bits: Vec<bool> = Vec::with_capacity(spec.total_data_cw * 8);
    let push_bits = |buf: &mut Vec<bool>, val: u32, len: usize| {
        for i in (0..len).rev() {
            buf.push(((val >> i) & 1) != 0);
        }
    };
    push_bits(&mut bits, 0b0100, 4); // Byte mode
    push_bits(
        &mut bits,
        payload.len() as u32,
        if spec.version <= 9 { 8 } else { 16 },
    );
    for &b in payload {
        push_bits(&mut bits, b as u32, 8);
    }
    let cap_bits = spec.total_data_cw * 8;
    let term = (cap_bits - bits.len()).min(4);
    push_bits(&mut bits, 0, term);
    while bits.len() % 8 != 0 {
        bits.push(false);
    }
    let mut data_cw: Vec<u8> = Vec::with_capacity(spec.total_data_cw);
    for chunk in bits.chunks(8) {
        let mut byte = 0u8;
        for &bit in chunk {
            byte = (byte << 1) | u8::from(bit);
        }
        data_cw.push(byte);
    }
    let pad_bytes = [0xECu8, 0x11u8];
    let mut pad_idx = 0;
    while data_cw.len() < spec.total_data_cw {
        data_cw.push(pad_bytes[pad_idx % 2]);
        pad_idx += 1;
    }

    // Split into RS blocks & interleave
    let mut data_blocks: Vec<Vec<u8>> = Vec::new();
    let mut ec_blocks: Vec<Vec<u8>> = Vec::new();
    let mut offset = 0;
    for _ in 0..spec.g1_blocks {
        let blk = data_cw[offset..offset + spec.g1_data_cw].to_vec();
        ec_blocks.push(rs_ec_codewords(&blk, spec.ec_cw_per_block));
        data_blocks.push(blk);
        offset += spec.g1_data_cw;
    }
    for _ in 0..spec.g2_blocks {
        let blk = data_cw[offset..offset + spec.g2_data_cw].to_vec();
        ec_blocks.push(rs_ec_codewords(&blk, spec.ec_cw_per_block));
        data_blocks.push(blk);
        offset += spec.g2_data_cw;
    }
    let max_dlen = data_blocks.iter().map(Vec::len).max().unwrap_or(0);
    let mut interleaved: Vec<u8> = Vec::new();
    for i in 0..max_dlen {
        for blk in &data_blocks {
            if i < blk.len() {
                interleaved.push(blk[i]);
            }
        }
    }
    for i in 0..spec.ec_cw_per_block {
        for blk in &ec_blocks {
            interleaved.push(blk[i]);
        }
    }

    let size = spec.version * 4 + 17;
    let mut mods = vec![vec![false; size]; size];
    let mut is_fn = vec![vec![false; size]; size];
    let set_fn =
        |mods: &mut [Vec<bool>], is_fn: &mut [Vec<bool>], r: usize, c: usize, dark: bool| {
            mods[r][c] = dark;
            is_fn[r][c] = true;
        };

    // Finder patterns + separators
    for &(fr, fc) in &[(0usize, 0usize), (0, size - 7), (size - 7, 0)] {
        for dr in -1i32..=7 {
            for dc in -1i32..=7 {
                let rr = fr as i32 + dr;
                let cc = fc as i32 + dc;
                if rr < 0 || cc < 0 || rr >= size as i32 || cc >= size as i32 {
                    continue;
                }
                let in_finder = (0..=6).contains(&dr) && (0..=6).contains(&dc);
                let dark = in_finder
                    && (dr == 0
                        || dr == 6
                        || dc == 0
                        || dc == 6
                        || ((2..=4).contains(&dr) && (2..=4).contains(&dc)));
                set_fn(&mut mods, &mut is_fn, rr as usize, cc as usize, dark);
            }
        }
    }
    // Timing patterns
    for i in 8..(size - 8) {
        let dark = i % 2 == 0;
        if !is_fn[6][i] {
            set_fn(&mut mods, &mut is_fn, 6, i, dark);
        }
        if !is_fn[i][6] {
            set_fn(&mut mods, &mut is_fn, i, 6, dark);
        }
    }
    // Alignment patterns
    for &ar in spec.align_coords {
        for &ac in spec.align_coords {
            if is_fn[ar][ac] {
                continue;
            }
            for dr in -2i32..=2 {
                for dc in -2i32..=2 {
                    let dist = dr.abs().max(dc.abs());
                    set_fn(
                        &mut mods,
                        &mut is_fn,
                        (ar as i32 + dr) as usize,
                        (ac as i32 + dc) as usize,
                        dist != 1,
                    );
                }
            }
        }
    }
    // Dark module + reserve format info areas
    set_fn(&mut mods, &mut is_fn, size - 8, 8, true);
    for i in 0..9 {
        if !is_fn[8][i] {
            is_fn[8][i] = true;
        }
        if !is_fn[i][8] {
            is_fn[i][8] = true;
        }
    }
    for i in 0..8 {
        is_fn[8][size - 1 - i] = true;
        is_fn[size - 1 - i][8] = true;
    }
    // Version info for v7..=10
    if spec.version >= 7 {
        let vbits = QR_VERSION_INFO[spec.version - 7];
        for i in 0..18 {
            let dark = ((vbits >> i) & 1) != 0;
            let a = size - 11 + (i % 3);
            let b = i / 3;
            set_fn(&mut mods, &mut is_fn, a, b, dark);
            set_fn(&mut mods, &mut is_fn, b, a, dark);
        }
    }

    // Place data bits in zig-zag order
    let mut bit_idx = 0usize;
    let total_bits = interleaved.len() * 8;
    let mut right = size as i32 - 1;
    let mut upward = true;
    while right >= 1 {
        if right == 6 {
            right -= 1;
        }
        for step in 0..size {
            let r = if upward { size - 1 - step } else { step };
            for dx in 0..2 {
                let c = (right - dx) as usize;
                if !is_fn[r][c] {
                    let dark = if bit_idx < total_bits {
                        ((interleaved[bit_idx / 8] >> (7 - (bit_idx % 8))) & 1) != 0
                    } else {
                        false
                    };
                    mods[r][c] = dark;
                    bit_idx += 1;
                }
            }
        }
        upward = !upward;
        right -= 2;
    }

    // Evaluate all 8 masks & pick lowest penalty
    let mut best_mods = mods.clone();
    let mut best_penalty = u32::MAX;
    for mask in 0..8usize {
        let mut cand = mods.clone();
        for r in 0..size {
            for c in 0..size {
                if is_fn[r][c] {
                    continue;
                }
                let flip = match mask {
                    0 => (r + c) % 2 == 0,
                    1 => r % 2 == 0,
                    2 => c % 3 == 0,
                    3 => (r + c) % 3 == 0,
                    4 => ((r / 2) + (c / 3)) % 2 == 0,
                    5 => ((r * c) % 2) + ((r * c) % 3) == 0,
                    6 => (((r * c) % 2) + ((r * c) % 3)) % 2 == 0,
                    7 => (((r + c) % 2) + ((r * c) % 3)) % 2 == 0,
                    _ => false,
                };
                if flip {
                    cand[r][c] = !cand[r][c];
                }
            }
        }
        // Write format bits
        let fb = qr_format_bits_m(mask);
        for (i, cell) in cand[8].iter_mut().enumerate().take(6) {
            *cell = ((fb >> i) & 1) != 0;
        }
        cand[8][7] = ((fb >> 6) & 1) != 0;
        cand[8][8] = ((fb >> 7) & 1) != 0;
        cand[7][8] = ((fb >> 8) & 1) != 0;
        for i in 9..15 {
            cand[14 - i][8] = ((fb >> i) & 1) != 0;
        }
        for i in 0..8 {
            cand[size - 1 - i][8] = ((fb >> i) & 1) != 0;
        }
        for i in 8..15 {
            cand[8][size - 15 + i] = ((fb >> i) & 1) != 0;
        }
        let penalty = qr_penalty(&cand);
        if penalty < best_penalty {
            best_penalty = penalty;
            best_mods = cand;
        }
    }
    Some(best_mods)
}

fn qr_penalty(m: &[Vec<bool>]) -> u32 {
    let n = m.len();
    let mut score = 0u32;
    // Rule 1: adjacent runs >= 5
    for row in m.iter().take(n) {
        let mut run = 1u32;
        for c in 1..n {
            if row[c] == row[c - 1] {
                run += 1;
                if run == 5 {
                    score += 3;
                } else if run > 5 {
                    score += 1;
                }
            } else {
                run = 1;
            }
        }
    }
    for c in 0..n {
        let mut run = 1u32;
        for r in 1..n {
            if m[r][c] == m[r - 1][c] {
                run += 1;
                if run == 5 {
                    score += 3;
                } else if run > 5 {
                    score += 1;
                }
            } else {
                run = 1;
            }
        }
    }
    // Rule 2: 2x2 blocks
    for r in 0..(n - 1) {
        for c in 0..(n - 1) {
            let v = m[r][c];
            if m[r][c + 1] == v && m[r + 1][c] == v && m[r + 1][c + 1] == v {
                score += 3;
            }
        }
    }
    // Rule 4: dark ratio balance
    let dark: usize = m.iter().flatten().filter(|&&b| b).count();
    let total = n * n;
    let pct = (dark * 100) / total;
    score += ((pct.abs_diff(50)) / 5) as u32 * 10;
    score
}

fn png_crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn png_adler32(data: &[u8]) -> u32 {
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in data {
        s1 = (s1 + u32::from(b)) % 65521;
        s2 = (s2 + s1) % 65521;
    }
    (s2 << 16) | s1
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let crc = png_crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn b64_std_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub(crate) fn qr_png_data_uri(payload: &str) -> Option<String> {
    let matrix = encode_qr_matrix(payload.as_bytes())?;
    let scale = 6usize;
    let border = 3usize;
    let mods = matrix.len();
    let total_mods = mods + 2 * border;
    let px = total_mods * scale;
    // Build raw PNG scanlines: 1-bit grayscale (`bit_depth = 1, color_type = 0`)
    // keeps the PNG compact (~1-2 KB uncompressed) and crisp.
    let row_bytes = px.div_ceil(8);
    let mut raw = Vec::with_capacity(px * (1 + row_bytes));
    for py in 0..px {
        raw.push(0u8); // Filter type None
        let my = py / scale;
        let mut byte = 0u8;
        let mut bit_pos = 7u8;
        for px_i in 0..px {
            let mx = px_i / scale;
            let dark = my >= border
                && my < border + mods
                && mx >= border
                && mx < border + mods
                && matrix[my - border][mx - border];
            // 1 = white (255), 0 = black (0) in 1-bit grayscale
            if !dark {
                byte |= 1 << bit_pos;
            }
            if bit_pos == 0 {
                raw.push(byte);
                byte = 0;
                bit_pos = 7;
            } else {
                bit_pos -= 1;
            }
        }
        if bit_pos != 7 {
            raw.push(byte);
        }
    }

    // Wrap raw scanlines in stored zlib stream (RFC 1950 + RFC 1951 BTYPE=00).
    let mut zdata = Vec::with_capacity(raw.len() + 64);
    zdata.push(0x78); // CMF
    zdata.push(0x01); // FLG
    let mut offset = 0;
    while offset < raw.len() {
        let chunk_len = (raw.len() - offset).min(65535);
        let is_final = offset + chunk_len >= raw.len();
        zdata.push(u8::from(is_final));
        let len16 = chunk_len as u16;
        zdata.extend_from_slice(&len16.to_le_bytes());
        zdata.extend_from_slice(&(!len16).to_le_bytes());
        zdata.extend_from_slice(&raw[offset..offset + chunk_len]);
        offset += chunk_len;
    }
    zdata.extend_from_slice(&png_adler32(&raw).to_be_bytes());

    let mut png = Vec::with_capacity(zdata.len() + 64);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&(px as u32).to_be_bytes());
    ihdr.extend_from_slice(&(px as u32).to_be_bytes());
    ihdr.push(1); // bit depth = 1
    ihdr.push(0); // color type = grayscale
    ihdr.push(0); // compression
    ihdr.push(0); // filter
    ihdr.push(0); // interlace
    push_png_chunk(&mut png, b"IHDR", &ihdr);
    push_png_chunk(&mut png, b"IDAT", &zdata);
    push_png_chunk(&mut png, b"IEND", &[]);
    Some(format!("data:image/png;base64,{}", b64_std_encode(&png)))
}

#[cfg(test)]
mod qr_tests {
    use super::*;

    #[test]
    fn mobile_download_overrides_reject_credentials_and_unsafe_schemes() {
        for raw in [
            "javascript:alert(1)",
            "//foreign.test/app",
            "/\\foreign.test",
            "https://user:secret@example.test/app",
            "/app?token=secret",
        ] {
            assert_eq!(client_url(raw.into()), None);
        }
        for raw in ["/downloads/tofu.apk", "https://example.test/app"] {
            assert_eq!(client_url(raw.into()).as_deref(), Some(raw));
        }
    }

    #[test]
    fn qr_encoder_emits_valid_finder_patterns_and_png() {
        let matrix = encode_qr_matrix(b"http://127.0.0.1:8080/api/v4/mobile/android/apk").unwrap();
        let n = matrix.len();
        assert!(n >= 21 && (n - 17) % 4 == 0);
        // Verify top-left 7x7 finder corners
        assert!(matrix[0][0] && matrix[0][6] && matrix[6][0] && matrix[6][6] && matrix[3][3]);
        assert!(!matrix[1][1] && !matrix[1][5] && !matrix[5][1] && !matrix[5][5]);
        let uri = qr_png_data_uri(
            "tofu://connect?url=http%3A%2F%2F127.0.0.1%3A8080%2F&name=127.0.0.1%3A8080",
        )
        .unwrap();
        assert!(uri.starts_with("data:image/png;base64,iVBORw0KGgo"));
    }

    #[test]
    fn has_embedded_userinfo_handles_multibyte_chinese_text() {
        assert!(has_embedded_userinfo(
            "测试https://user:pass@example.com/路径"
        ));
        assert!(has_embedded_userinfo("中文//user@example.com/路径"));
        assert!(!has_embedded_userinfo("中文测试普通消息"));
        assert!(!has_embedded_userinfo("测试https://example.com/路径"));
    }

    #[tokio::test]
    async fn android_link_and_apk_enforce_defensive_scope_guards() {
        struct EmptyStore;
        impl crate::routes::ApiStoragePort for EmptyStore {
            fn query(
                &self,
                _op: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, crate::routes::RouteStorageError> {
                Ok(Value::Null)
            }
            fn command(
                &self,
                _op: &str,
                _payload: &Map<String, Value>,
                _cid: Option<&str>,
            ) -> Result<Value, crate::routes::RouteStorageError> {
                Ok(Value::Null)
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(std::sync::Arc::new(EmptyStore))
            .with_project_root(tmp.path().to_path_buf());
        let make_ctx = |scopes: &[&str]| AuthContext {
            key_id: "k-mob".to_owned(),
            name: "mob".to_owned(),
            scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: String::new(),
            tenant_id: None,
        };
        let apk_only = make_ctx(&["mobile:apk"]);
        let chat_only = make_ctx(&["chat"]);

        let link_denied = handle(
            &routes,
            &Method::GET,
            "/api/v4/mobile/android/link",
            None,
            &HeaderMap::new(),
            b"",
            None,
            Some(&apk_only),
            "req-1",
        )
        .await
        .unwrap();
        assert_eq!(link_denied.status(), StatusCode::FORBIDDEN);

        let apk_denied = handle(
            &routes,
            &Method::GET,
            "/api/v4/mobile/android/apk",
            None,
            &HeaderMap::new(),
            b"",
            None,
            Some(&chat_only),
            "req-2",
        )
        .await
        .unwrap();
        assert_eq!(apk_denied.status(), StatusCode::FORBIDDEN);

        let apk_allowed = handle(
            &routes,
            &Method::GET,
            "/api/v4/mobile/android/apk",
            None,
            &HeaderMap::new(),
            b"",
            None,
            Some(&apk_only),
            "req-3",
        )
        .await
        .unwrap();
        // No APK file on disk -> 404 (not 401/403).
        assert_eq!(apk_allowed.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn android_link_sets_private_no_store_and_no_referrer_without_embedded_token() {
        use http_body_util::BodyExt;

        struct FailingCreateStore;
        impl crate::routes::ApiStoragePort for FailingCreateStore {
            fn query(
                &self,
                _op: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, crate::routes::RouteStorageError> {
                Ok(Value::Null)
            }
            fn command(
                &self,
                _op: &str,
                _payload: &Map<String, Value>,
                _cid: Option<&str>,
            ) -> Result<Value, crate::routes::RouteStorageError> {
                Err(crate::routes::RouteStorageError::new(
                    "database_conflict",
                    "simulated create failure",
                    false,
                    None,
                    None,
                ))
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(std::sync::Arc::new(FailingCreateStore))
            .with_project_root(tmp.path().to_path_buf());
        let admin = crate::auth::open_mode_admin_context(1, None).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::HOST,
            HeaderValue::from_static("127.0.0.1:15000"),
        );

        let get_resp = handle(
            &routes,
            &Method::GET,
            "/api/v4/mobile/android/link",
            None,
            &headers,
            b"",
            None,
            Some(&admin),
            "req-link-get",
        )
        .await
        .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        assert_eq!(
            get_resp
                .headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        assert_eq!(
            get_resp
                .headers()
                .get(REFERRER_POLICY)
                .and_then(|v| v.to_str().ok()),
            Some("no-referrer")
        );
        assert!(get_resp.headers().get(http::header::ETAG).is_none());
        let body_bytes = get_resp.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(body["data"]["tokenEmbedded"], Value::Bool(false));

        let head_resp = handle(
            &routes,
            &Method::HEAD,
            "/api/v4/mobile/android/link",
            None,
            &headers,
            b"",
            None,
            Some(&admin),
            "req-link-head",
        )
        .await
        .unwrap();
        assert_eq!(head_resp.status(), StatusCode::OK);
        assert_eq!(
            head_resp
                .headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        assert_eq!(
            head_resp
                .headers()
                .get(REFERRER_POLICY)
                .and_then(|v| v.to_str().ok()),
            Some("no-referrer")
        );
        assert!(head_resp.headers().get(http::header::ETAG).is_none());

        // Also cover the available-APK branch when credential minting fails (GET) or is skipped (HEAD).
        let apk_dir = tmp.path().join("android/app/build/outputs/apk/release");
        std::fs::create_dir_all(&apk_dir).unwrap();
        std::fs::write(apk_dir.join("app-release.apk"), b"PK\x03\x04TEST_APK").unwrap();
        for (req_method, req_id) in [(Method::GET, "req-apk-get"), (Method::HEAD, "req-apk-head")] {
            let resp = handle(
                &routes,
                &req_method,
                "/api/v4/mobile/android/link",
                None,
                &headers,
                b"",
                None,
                Some(&admin),
                req_id,
            )
            .await
            .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(
                resp.headers()
                    .get(CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("private, no-store")
            );
            assert_eq!(
                resp.headers()
                    .get(REFERRER_POLICY)
                    .and_then(|v| v.to_str().ok()),
                Some("no-referrer")
            );
            assert!(resp.headers().get(http::header::ETAG).is_none());
            if req_method == Method::GET {
                let bytes = resp.into_body().collect().await.unwrap().to_bytes();
                let parsed: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(parsed["data"]["available"], Value::Bool(true));
                assert_eq!(parsed["data"]["tokenEmbedded"], Value::Bool(false));
            }
        }
    }

    use tofu_contracts::account_patch::{OperatorKeyMutation, OPERATOR_KEY_FIELD};

    type RecordedCommand = (String, Map<String, Value>, Option<String>);

    #[derive(Default)]
    struct RecordingStore {
        sqlite_owner: Option<u64>,
        commands: Mutex<Vec<RecordedCommand>>,
    }

    impl RecordingStore {
        fn take_credential(&self) -> (Map<String, Value>, Option<String>) {
            let mut commands = self.commands.lock().unwrap();
            assert_eq!(commands.len(), 1);
            let (op, payload, cid) = commands.pop().unwrap();
            assert_eq!(op, "credential.create");
            (payload, cid)
        }
    }

    impl crate::routes::ApiStoragePort for RecordingStore {
        fn bound_sqlite_owner(&self) -> Option<u64> {
            self.sqlite_owner
        }
        fn query(
            &self,
            _op: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            Ok(Value::Null)
        }
        fn command(
            &self,
            op: &str,
            payload: &Map<String, Value>,
            cid: Option<&str>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            self.commands.lock().unwrap().push((
                op.to_owned(),
                payload.clone(),
                cid.map(str::to_owned),
            ));
            let id = payload
                .get(OPERATOR_KEY_FIELD)
                .and_then(|inner| inner.get("credential_id"))
                .or_else(|| payload.get("credential_id"))
                .cloned()
                .unwrap_or(Value::Null);
            Ok(json!({ "id": id }))
        }
    }

    #[tokio::test]
    async fn mint_apk_download_token_preserves_empty_account_user_id_and_command_id() {
        let store = std::sync::Arc::new(RecordingStore::default());
        let routes = NativeRoutes::with_store(store.clone());
        let open_admin = crate::auth::open_mode_admin_context(1, None).unwrap();
        let token = mint_apk_download_token(&routes, 1, Some(&open_admin)).await;
        assert!(token
            .as_deref()
            .is_some_and(|t| t.starts_with("tofu_live_")));

        {
            let (payload, cid) = store.take_credential();
            assert_eq!(payload.get("account_user_id"), Some(&json!("")));
            assert_eq!(payload.get("owner_user_id"), Some(&json!(1)));
            assert_eq!(payload.get("scopes"), Some(&json!([MOBILE_APK_SCOPE])));
            let key_id = payload
                .get("credential_id")
                .and_then(Value::as_str)
                .expect("credential_id");
            assert!(key_id.starts_with("k_"));
            assert_eq!(
                cid.as_deref(),
                Some(format!("credential.create:{key_id}").as_str())
            );
        }

        let named_admin = AuthContext {
            account_user_id: "  acct_42  ".to_owned(),
            ..open_admin
        };
        assert!(mint_apk_download_token(&routes, 1, Some(&named_admin))
            .await
            .is_some());
        let (payload, _) = store.take_credential();
        assert_eq!(payload.get("account_user_id"), Some(&json!("acct_42")));
    }

    #[tokio::test]
    async fn mint_apk_download_token_wraps_operator_key_in_sqlite_password_mode() {
        let store = std::sync::Arc::new(RecordingStore {
            sqlite_owner: Some(1),
            ..Default::default()
        });
        let routes = NativeRoutes::with_store(store.clone());

        // SQLite password-mode admin wraps `credential.create` via `operator_key_payload`.
        let password_admin = AuthContext {
            key_id: "k_admin_session".to_owned(),
            name: "Admin session".to_owned(),
            scopes: [ADMIN_SCOPE.to_owned()].into_iter().collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: "  acct_admin  ".to_owned(),
            tenant_id: None,
        };
        let token = mint_apk_download_token(&routes, 1, Some(&password_admin))
            .await
            .expect("password-mode admin mints APK token");
        assert!(token.starts_with("tofu_live_"));

        let (payload, cid) = store.take_credential();
        assert!(
            payload.contains_key(OPERATOR_KEY_FIELD),
            "SQLite password mode must wrap payload under {OPERATOR_KEY_FIELD}"
        );
        assert!(
            !serde_json::to_string(&payload)
                .unwrap()
                .contains(token.as_str()),
            "recorded storage payload must not contain plaintext token"
        );
        let mutation: OperatorKeyMutation = serde_json::from_value(Value::Object(payload.clone()))
            .expect("valid OperatorKeyMutation");
        assert_eq!(mutation.sqlite_actor_owner("credential.create"), Some(1));
        assert_eq!(payload.get("user_id"), Some(&json!(1)));
        assert_eq!(
            payload.get("actor"),
            Some(&json!({
                "kind": "credential",
                "owner_user_id": 1,
                "credential_id": "k_admin_session",
                "tenant_id": "",
            }))
        );
        let inner = payload[OPERATOR_KEY_FIELD]
            .as_object()
            .expect("operator_key object");
        assert_eq!(inner.get("owner_user_id"), Some(&json!(1)));
        assert_eq!(inner.get("tenant_id"), Some(&json!("")));
        assert_eq!(inner.get("account_user_id"), Some(&json!("acct_admin")));
        assert_eq!(inner.get("scopes"), Some(&json!([MOBILE_APK_SCOPE])));
        assert_eq!(
            inner.get("metadata"),
            Some(&json!({ "kind": "mobile_apk_download" }))
        );
        let created_at = inner["created_at"].as_f64().expect("created_at f64");
        let expires_at = inner["expires_at"].as_f64().expect("expires_at f64");
        let ttl = expires_at - created_at;
        assert!(
            created_at.is_finite()
                && expires_at.is_finite()
                && ttl > 0.0
                && ttl <= APK_DOWNLOAD_TOKEN_TTL_SECS
        );
        let key_id = inner["credential_id"].as_str().expect("credential_id");
        assert_eq!(
            cid.as_deref(),
            Some(format!("credential.create:{key_id}").as_str())
        );

        // SQLite open-mode admin keeps raw payload (no `OPERATOR_KEY_FIELD`).
        let open_admin = crate::auth::open_mode_admin_context(1, None).unwrap();
        let open_token = mint_apk_download_token(&routes, 1, Some(&open_admin))
            .await
            .expect("open-mode admin mints APK token");
        assert!(open_token.starts_with("tofu_live_"));
        let (raw, _) = store.take_credential();
        assert!(!raw.contains_key(OPERATOR_KEY_FIELD));
        assert_eq!(raw.get("scopes"), Some(&json!([MOBILE_APK_SCOPE])));
        assert_eq!(
            raw.get("metadata"),
            Some(&json!({ "kind": "mobile_apk_download" }))
        );

        // SQLite password-mode admin without `key_id`, wrong owner, or named tenant is refused
        // without issuing `credential.create`.
        for invalid in [
            AuthContext {
                key_id: String::new(),
                ..password_admin.clone()
            },
            AuthContext {
                owner_user_id: Some(2),
                ..password_admin.clone()
            },
            AuthContext {
                tenant_id: Some("acme".to_owned()),
                ..password_admin
            },
        ] {
            assert!(mint_apk_download_token(&routes, 1, Some(&invalid))
                .await
                .is_none());
        }
        assert!(store.commands.lock().unwrap().is_empty());
    }

    struct BoundedStubStore;
    impl crate::routes::ApiStoragePort for BoundedStubStore {
        fn query(
            &self,
            _op: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            Ok(Value::Null)
        }
        fn command(
            &self,
            _op: &str,
            _payload: &Map<String, Value>,
            _cid: Option<&str>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            Ok(Value::Null)
        }
    }

    fn padded_line(prefix: &str, suffix: &str, total_len: usize) -> String {
        let pad = "a".repeat(total_len - prefix.len() - suffix.len());
        format!("{prefix}{pad}{suffix}")
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed");
    }

    #[cfg(unix)]
    async fn run_async_fifo_read<T, F>(fifo: &Path, label: &str, fut: F) -> T
    where
        F: std::future::Future<Output = T>,
    {
        match tokio::time::timeout(std::time::Duration::from_secs(2), fut).await {
            Ok(val) => val,
            Err(_) => {
                let _ = rustix::fs::open(
                    fifo,
                    rustix::fs::OFlags::WRONLY
                        | rustix::fs::OFlags::NONBLOCK
                        | rustix::fs::OFlags::CLOEXEC,
                    rustix::fs::Mode::empty(),
                );
                panic!("{label} blocked on FIFO");
            }
        }
    }

    fn apk_rel_path(root: &Path) -> PathBuf {
        root.join("android")
            .join("app")
            .join("build")
            .join("outputs")
            .join("apk")
            .join("release")
            .join("app-release.apk")
    }

    fn gradle_rel_path(root: &Path) -> PathBuf {
        root.join("android").join("app").join("build.gradle.kts")
    }

    async fn fetch_client_reports(data_dir: &Path, owner_id: i64) -> Vec<Value> {
        use http_body_util::BodyExt;
        let routes = NativeRoutes::with_store(std::sync::Arc::new(BoundedStubStore))
            .with_data_dir(data_dir.to_path_buf());
        let principal = crate::auth::open_mode_admin_context(owner_id, None).unwrap();
        let resp = handle(
            &routes,
            &Method::GET,
            "/api/v4/mobile/client-report",
            None,
            &HeaderMap::new(),
            &[],
            None,
            Some(&principal),
            "req-mob-read",
        )
        .await
        .expect("matched client-report GET");
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        body["data"]["reports"].as_array().cloned().unwrap()
    }

    #[tokio::test]
    async fn bounded_nofollow_mobile_reads_and_append_hardening() {
        let tmp = tempfile::tempdir().unwrap();

        // 1. local_apk: missing, valid, symlink, FIFO.
        let empty_root = tmp.path().join("apk-empty");
        let empty_routes = NativeRoutes::with_store(std::sync::Arc::new(BoundedStubStore))
            .with_project_root(empty_root);
        assert!(local_apk(&empty_routes).await.is_none());

        let ok_root = tmp.path().join("apk-ok");
        let ok_apk = apk_rel_path(&ok_root);
        std::fs::create_dir_all(ok_apk.parent().unwrap()).unwrap();
        std::fs::write(&ok_apk, b"PK\x03\x04payload").unwrap();
        let ok_routes = NativeRoutes::with_store(std::sync::Arc::new(BoundedStubStore))
            .with_project_root(ok_root);
        assert!(local_apk(&ok_routes).await.is_some());

        // 2. parse_android_gradle_version_async: missing, valid, oversize, symlink, FIFO.
        let gradle_empty = tmp.path().join("gradle-empty");
        assert_eq!(
            parse_android_gradle_version_async(&gradle_empty).await,
            None
        );

        let gradle_ok_root = tmp.path().join("gradle-ok");
        let gradle_ok = gradle_rel_path(&gradle_ok_root);
        std::fs::create_dir_all(gradle_ok.parent().unwrap()).unwrap();
        std::fs::write(&gradle_ok, "versionName = \"9.8.7\"\n").unwrap();
        assert_eq!(
            parse_android_gradle_version_async(&gradle_ok_root)
                .await
                .as_deref(),
            Some("9.8.7")
        );

        let gradle_big_root = tmp.path().join("gradle-big");
        let gradle_big = gradle_rel_path(&gradle_big_root);
        std::fs::create_dir_all(gradle_big.parent().unwrap()).unwrap();
        std::fs::write(
            &gradle_big,
            padded_line(
                "versionName = \"9.8.7\"\n// ",
                "\n",
                crate::MAX_NATIVE_JSON_BODY_BYTES + 1,
            ),
        )
        .unwrap();
        assert_eq!(
            parse_android_gradle_version_async(&gradle_big_root).await,
            None
        );

        // 3. client-reports.jsonl read: missing, valid + owner_id scoping, oversize.
        let rep_empty = tmp.path().join("rep-empty");
        assert!(fetch_client_reports(&rep_empty, 1).await.is_empty());

        let rep_ok = tmp.path().join("rep-ok");
        let rep_ok_dir = rep_ok.join("client_reports");
        let rep_ok_file = rep_ok_dir.join(CURRENT_NAME);
        assert!(append_report_line(&rep_ok_dir, "{\"owner\":1,\"id\":\"r1\"}\n").is_ok());
        assert!(append_report_line(&rep_ok_dir, "{\"owner\":2,\"id\":\"r2\"}\n").is_ok());
        let owner1 = fetch_client_reports(&rep_ok, 1).await;
        assert_eq!(owner1.len(), 1);
        assert_eq!(owner1[0]["id"], json!("r1"));
        let owner2 = fetch_client_reports(&rep_ok, 2).await;
        assert_eq!(owner2.len(), 1);
        assert_eq!(owner2[0]["id"], json!("r2"));

        let rep_big = tmp.path().join("rep-big");
        let rep_big_dir = rep_big.join("client_reports");
        std::fs::create_dir_all(&rep_big_dir).unwrap();
        std::fs::write(
            rep_big_dir.join(CURRENT_NAME),
            padded_line(
                "{\"owner\":1,\"id\":\"big\",\"pad\":\"",
                "\"}\n",
                (MAX_SEGMENT_BYTES as usize) + 1,
            ),
        )
        .unwrap();
        assert!(fetch_client_reports(&rep_big, 1).await.is_empty());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            // Fresh append creates 0o600.
            let mode = std::fs::symlink_metadata(&rep_ok_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "client-reports.jsonl must be created 0o600");

            // local_apk refuses symlink and FIFO.
            let apk_link_root = tmp.path().join("apk-link");
            let apk_link = apk_rel_path(&apk_link_root);
            std::fs::create_dir_all(apk_link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&ok_apk, &apk_link).unwrap();
            let apk_link_routes = NativeRoutes::with_store(std::sync::Arc::new(BoundedStubStore))
                .with_project_root(apk_link_root);
            assert!(local_apk(&apk_link_routes).await.is_none());

            let apk_fifo_root = tmp.path().join("apk-fifo");
            let apk_fifo = apk_rel_path(&apk_fifo_root);
            std::fs::create_dir_all(apk_fifo.parent().unwrap()).unwrap();
            make_fifo(&apk_fifo);
            let apk_fifo_routes = NativeRoutes::with_store(std::sync::Arc::new(BoundedStubStore))
                .with_project_root(apk_fifo_root);
            assert!(
                run_async_fifo_read(&apk_fifo, "local_apk", local_apk(&apk_fifo_routes))
                    .await
                    .is_none()
            );

            // gradle version refuses symlink (fresh and after replacing cached regular file) & FIFO.
            let gradle_link_root = tmp.path().join("gradle-link");
            let gradle_link = gradle_rel_path(&gradle_link_root);
            std::fs::create_dir_all(gradle_link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&gradle_ok, &gradle_link).unwrap();
            assert_eq!(
                parse_android_gradle_version_async(&gradle_link_root).await,
                None
            );

            let gradle_swap_root = tmp.path().join("gradle-swap");
            let gradle_swap = gradle_rel_path(&gradle_swap_root);
            std::fs::create_dir_all(gradle_swap.parent().unwrap()).unwrap();
            std::fs::copy(&gradle_ok, &gradle_swap).unwrap();
            assert_eq!(
                parse_android_gradle_version_async(&gradle_swap_root)
                    .await
                    .as_deref(),
                Some("9.8.7")
            );
            std::fs::remove_file(&gradle_swap).unwrap();
            std::os::unix::fs::symlink(&gradle_ok, &gradle_swap).unwrap();
            assert_eq!(
                parse_android_gradle_version_async(&gradle_swap_root).await,
                None
            );

            let gradle_fifo_root = tmp.path().join("gradle-fifo");
            let gradle_fifo = gradle_rel_path(&gradle_fifo_root);
            std::fs::create_dir_all(gradle_fifo.parent().unwrap()).unwrap();
            make_fifo(&gradle_fifo);
            assert_eq!(
                run_async_fifo_read(
                    &gradle_fifo,
                    "parse_android_gradle_version_async",
                    parse_android_gradle_version_async(&gradle_fifo_root),
                )
                .await,
                None
            );

            // client-reports read refuses symlink and FIFO.
            let rep_link = tmp.path().join("rep-link");
            let rep_link_dir = rep_link.join("client_reports");
            std::fs::create_dir_all(&rep_link_dir).unwrap();
            std::os::unix::fs::symlink(&rep_ok_file, rep_link_dir.join(CURRENT_NAME)).unwrap();
            assert!(fetch_client_reports(&rep_link, 1).await.is_empty());

            let rep_fifo = tmp.path().join("rep-fifo");
            let rep_fifo_dir = rep_fifo.join("client_reports");
            std::fs::create_dir_all(&rep_fifo_dir).unwrap();
            let rep_fifo_file = rep_fifo_dir.join(CURRENT_NAME);
            make_fifo(&rep_fifo_file);
            assert!(run_async_fifo_read(
                &rep_fifo_file,
                "client-report read",
                fetch_client_reports(&rep_fifo, 1),
            )
            .await
            .is_empty());

            // append_report_line refuses symlink to existing file without modifying target.
            let target = tmp.path().join("existing-target.jsonl");
            std::fs::write(&target, "untouched\n").unwrap();
            let append_link_dir = tmp.path().join("append-link");
            std::fs::create_dir_all(&append_link_dir).unwrap();
            std::os::unix::fs::symlink(&target, append_link_dir.join(CURRENT_NAME)).unwrap();
            assert!(append_report_line(&append_link_dir, "{\"id\":\"x\"}\n").is_err());
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched\n");

            // append_report_line refuses dangling symlink without creating target.
            let dangling_target = tmp.path().join("dangling-target.jsonl");
            let append_dangling_dir = tmp.path().join("append-dangling");
            std::fs::create_dir_all(&append_dangling_dir).unwrap();
            std::os::unix::fs::symlink(&dangling_target, append_dangling_dir.join(CURRENT_NAME))
                .unwrap();
            assert!(append_report_line(&append_dangling_dir, "{\"id\":\"x\"}\n").is_err());
            assert!(!dangling_target.exists());

            // append_report_line refuses symlink to > MAX_SEGMENT_BYTES target without rotating it.
            let big_target = tmp.path().join("big-target.jsonl");
            std::fs::File::create(&big_target)
                .unwrap()
                .set_len(MAX_SEGMENT_BYTES + 1)
                .unwrap();
            let append_big_link_dir = tmp.path().join("append-big-link");
            std::fs::create_dir_all(&append_big_link_dir).unwrap();
            std::os::unix::fs::symlink(&big_target, append_big_link_dir.join(CURRENT_NAME))
                .unwrap();
            assert!(append_report_line(&append_big_link_dir, "{\"id\":\"x\"}\n").is_err());
            assert!(
                std::fs::symlink_metadata(append_big_link_dir.join(CURRENT_NAME))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );

            // append_report_line refuses FIFO (no reader) without blocking.
            let append_fifo_dir = tmp.path().join("append-fifo");
            std::fs::create_dir_all(&append_fifo_dir).unwrap();
            let append_fifo = append_fifo_dir.join(CURRENT_NAME);
            make_fifo(&append_fifo);
            let dir_bg = append_fifo_dir.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            let join = std::thread::spawn(move || {
                let _ = tx.send(append_report_line(&dir_bg, "{\"id\":\"fifo\"}\n"));
            });
            match rx.recv_timeout(std::time::Duration::from_secs(2)) {
                Ok(res) => {
                    let _ = join.join();
                    assert!(res.is_err(), "append_report_line must reject FIFO");
                }
                Err(_) => {
                    let _reader = rustix::fs::open(
                        &append_fifo,
                        rustix::fs::OFlags::RDONLY
                            | rustix::fs::OFlags::NONBLOCK
                            | rustix::fs::OFlags::CLOEXEC,
                        rustix::fs::Mode::empty(),
                    );
                    let _ = join.join();
                    panic!("append_report_line blocked on FIFO");
                }
            }

            // append_report_line refuses FIFO even with an open reader (post-open is_file check).
            let reader_fd = rustix::fs::open(
                &append_fifo,
                rustix::fs::OFlags::RDONLY
                    | rustix::fs::OFlags::NONBLOCK
                    | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            )
            .unwrap();
            assert!(append_report_line(&append_fifo_dir, "{\"id\":\"fifo2\"}\n").is_err());
            let mut reader_file = std::fs::File::from(reader_fd);
            let mut buf = [0u8; 32];
            match std::io::Read::read(&mut reader_file, &mut buf) {
                Ok(0) => {}
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                other => panic!("expected 0 bytes written to FIFO, got {other:?}"),
            }
        }
    }
}
