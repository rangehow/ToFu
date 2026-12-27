//! Native Rust HTML shell page rendering (`/`, `/index.html`, `/admin`, `/admin/`,
//! `/login`, `/login/`, `/signup`, `/signup/`, `/dashboard`, `/dashboard/`,
//! `/favicon.ico`, `/favicon.svg`) and pre-auth retired API major 426 gate
//! (`/api/v1/*`, `/api/v3/*`), matching `packages/tofu-front-rs/host/src/routes/mod.rs` and `packages/tofu-front-rs/host/src/routes/envelopes.rs`
//! byte-for-byte.

use crate::auth_mode::AuthMode;
use crate::routes::database_panel::{
    read_regular_nofollow_bounded, read_regular_nofollow_to_string_bounded,
};
use crate::routes::{random_hex, serve_conditional_file, sha256_hex, NativeRoutes};
use crate::static_http::{accepts_gzip, gzip_if_smaller, serve_bytes, StaticOptions};
use crate::{full_body, BoxBody};
use bytes::Bytes;
use hmac::{Hmac, Mac};
use http::header::{
    HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, COOKIE,
    LINK, SET_COOKIE, VARY,
};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Value};
use sha2::Sha256;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

type HmacSha256 = Hmac<Sha256>;

const APP_ASSET_MARKER: &str = "<!-- TOFU_APP_ASSETS -->";
const ADMIN_ASSET_MARKER: &str = "<!-- TOFU_ADMIN_ASSETS -->";
const TRADING_ASSET_MARKER: &str = "<!-- TOFU_TRADING_ASSETS -->";
const UPGRADE_URL: &str = "/api/v4/meta";
const SESSION_COOKIE_MAX_AGE: u64 = 86_400 * 30;
const PUSH_SESSION_COOKIE: &str = "tofu_push_session";
const SESSION_COOKIE: &str = "tofu_session";
const UI_LANG_COOKIE: &str = "tofu_ui_lang";

const FONT_PRELOAD_BASENAMES: &[&str] = &[
    "LDIbaomQNQcsA88c7O9yZ4KMCoOg4IA6-91aHEjcWuA_qU7NSg",
    "LDIbaomQNQcsA88c7O9yZ4KMCoOg4IA6-91aHEjcWuA_d0nNSg",
    "LDIbaomQNQcsA88c7O9yZ4KMCoOg4IA6-91aHEjcWuA_TknNSg",
];

fn private_index_unauthorized_html(
    login_token: Option<&str>,
    auth_mode: AuthMode,
    loopback: bool,
) -> String {
    let local_login = match login_token {
        Some(token) => format!(
            "<a class=\"primary\" href=\"/?token={}\">Open Tofu on this device</a>",
            html_escape_attr(token)
        ),
        None => "<a class=\"primary\" href=\"/login?next=%2F\">Go to sign in</a>".to_owned(),
    };
    let explanation = if auth_mode == AuthMode::Open && !loopback {
        "<p>This Tofu instance is in <strong>open</strong> mode, and open-mode \
         access is limited to this machine. The browser can sign in with the \
         owner account created on first run, or use a private login link.</p>\
         <p class=\"hint\">If you are on the machine running Tofu, open \
         <code>http://localhost:15000</code>. If you use a port forward, the \
         forwarded request must arrive from loopback.</p>"
            .to_owned()
    } else {
        "<p>This Tofu instance requires a credential. Sign in with the owner \
         account, or open the private login link you received.</p>\
         <p class=\"hint\">The owner account is created from the sign-in page on \
         first run. A private link contains a one-time <code>?token=…</code> \
         value; paste the whole link into the sign-in page.</p>"
            .to_owned()
    };
    format!(
        "<!doctype html><html lang=\"zh-CN\"><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<title>登录 \u{2014} Tofu</title>\
<style>\
:root{{--paper:#f6f1e6;--card:#fffdf7;--ink:#1c1820;--muted:#716778;\
--line:#e3d9c8;--accent:#d9573b}}\
*{{box-sizing:border-box}}\
body{{margin:0;min-height:100vh;display:flex;align-items:center;\
justify-content:center;padding:24px;background:radial-gradient(1000px 650px at 5% -10%,#fff8e8,transparent 58%),\
linear-gradient(160deg,var(--paper),#efe7d6);color:var(--ink);\
font:14px/1.55 \"Plus Jakarta Sans\",\"PingFang SC\",\"Microsoft YaHei\",system-ui,sans-serif}}\
.card{{width:100%;max-width:430px;background:var(--card);border:1px solid #c6b59b99;\
border-radius:22px;padding:30px;box-shadow:0 24px 70px #2d1f1424}}\
.brand{{display:flex;align-items:center;gap:12px;margin-bottom:18px}}\
.brand img{{width:44px;height:44px}}\
.brand b{{font-size:24px;letter-spacing:-.03em}}\
h1{{margin:0 0 8px;font-size:23px;letter-spacing:-.02em}}\
p{{margin:0 0 12px;color:var(--muted)}}\
.hint{{font-size:12px}}\
code{{font:12px ui-monospace,Menlo,Consolas,monospace;background:#f1eadc;\
padding:.12em .38em;border-radius:5px}}\
a.primary{{display:inline-flex;align-items:center;justify-content:center;\
width:100%;height:46px;margin-top:8px;border-radius:12px;\
background:linear-gradient(180deg,#e36346,var(--accent));color:#fff;\
text-decoration:none;font-weight:800;box-shadow:0 9px 20px #d9573b3d}}\
a.primary:hover{{filter:brightness(1.04)}}\
</style>\
<div class=\"card\"><div class=\"brand\">\
<img src=\"/static/icons/tofu-welcome.svg\" alt=\"\"><b>Tofu</b></div>\
<h1>需要登录 / Sign in required</h1>\
<p>请使用管理员账号登录，或使用私有访问链接。</p>\
{local_login}\
<div style=\"margin-top:18px\">{explanation}</div>\
</div></html>"
    )
}

/// Browser navigations without a shell credential are sent to the graphical
/// sign-in page instead of a dead-end 401 document. API clients keep the 401
/// response so they never have to follow an HTML redirect.
pub(crate) fn browser_login_redirect(
    method: &Method,
    headers: &HeaderMap,
) -> Option<Response<BoxBody>> {
    if !matches!(method, &Method::GET | &Method::HEAD) {
        return None;
    }
    let accepts_html = headers
        .get(http::header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(',')
                .any(|part| part.trim().to_ascii_lowercase().starts_with("text/html"))
        });
    if !accepts_html {
        return None;
    }
    let body = if *method == Method::HEAD {
        full_body(Bytes::new())
    } else {
        full_body(Bytes::from_static(
            b"<!doctype html><meta charset=\"utf-8\"><title>Sign in \xe2\x80\x94 Tofu</title>\
              <a href=\"/login?next=%2F\">Sign in to Tofu</a>",
        ))
    };
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::SEE_OTHER;
    response.headers_mut().insert(
        http::header::LOCATION,
        HeaderValue::from_static("/login?next=%2F"),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Some(response)
}

pub(crate) fn private_index_unauthorized_response(
    method: &Method,
    login_token: Option<&str>,
    auth_mode: AuthMode,
    loopback: bool,
) -> Response<BoxBody> {
    let html = private_index_unauthorized_html(login_token, auth_mode, loopback);
    let length = html.len();
    let body = if *method == Method::HEAD {
        full_body(Bytes::new())
    } else {
        full_body(Bytes::from(html))
    };
    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::UNAUTHORIZED;
    resp.headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from(length));
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/// Return RFC 7807 `426 Upgrade Required` for retired API major prefixes
/// (`/api/v1`, `/api/v1/*`, `/api/v3`, `/api/v3/*`), matching
/// `packages/tofu-front-rs/host/src/routes/envelopes.rs` byte-for-byte.
pub(crate) fn retired_api_major_response(
    method: &Method,
    path: &str,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let retired = path == "/api/v1"
        || path.starts_with("/api/v1/")
        || path == "/api/v3"
        || path.starts_with("/api/v3/");
    if !retired {
        return None;
    }
    let payload = json!({
        "type": "urn:tofu:problem:api_version_upgrade_required",
        "title": "API client upgrade required",
        "status": 426,
        "detail": "This API major has been retired. Read the v4 metadata endpoint and install a compatible client before retrying.",
        "instance": path,
        "code": "api_version_upgrade_required",
        "requestId": if request_id.is_empty() { "unassigned" } else { request_id },
        "upgradeUrl": UPGRADE_URL,
    });
    let bytes = serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec());
    let len = bytes.len();
    let body = if *method == Method::HEAD {
        full_body(Bytes::new())
    } else {
        full_body(Bytes::from(bytes))
    };
    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::UPGRADE_REQUIRED;
    resp.headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from(len));
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/problem+json; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp.headers_mut().insert(
        LINK,
        HeaderValue::from_static("</api/v4/meta>; rel=\"latest-version\""),
    );
    Some(resp)
}

fn parse_cookies(headers: &HeaderMap) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for hv in headers.get_all(COOKIE) {
        if let Ok(s) = hv.to_str() {
            for part in s.split(';') {
                if let Some((k, v)) = part.split_once('=') {
                    let k = k.trim();
                    if !k.is_empty() {
                        out.insert(k.to_owned(), v.trim().to_owned());
                    }
                }
            }
        }
    }
    out
}

fn html_escape_attr(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

type FileStamp = Option<(SystemTime, u64)>;

fn file_stamp(path: &Path) -> FileStamp {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let mtime = meta.modified().ok()?;
    Some((mtime, meta.len()))
}

type UiLangCacheEntry = (FileStamp, String, HashSet<String>);

fn ui_lang_cache() -> &'static Mutex<HashMap<PathBuf, UiLangCacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, UiLangCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn resolve_ui_lang(project_root: &Path, cookies: &HashMap<String, String>) -> String {
    let manifest_path = project_root
        .join("frontend")
        .join("src")
        .join("i18n")
        .join("languages.json");
    let stamp = file_stamp(&manifest_path);
    let cached = ui_lang_cache().lock().ok().and_then(|guard| {
        guard.get(&manifest_path).and_then(|(s, def, allowed)| {
            if *s == stamp {
                Some((def.clone(), allowed.clone()))
            } else {
                None
            }
        })
    });
    let (default_lang, allowed) = match cached {
        Some(pair) => pair,
        None => {
            let parsed = read_regular_nofollow_to_string_bounded(
                &manifest_path,
                crate::MAX_NATIVE_JSON_BODY_BYTES,
            )
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .map(|v| {
                let def = v
                    .get("default")
                    .and_then(Value::as_str)
                    .unwrap_or("zh")
                    .to_owned();
                let list: HashSet<String> = v
                    .get("languages")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|e| {
                                e.get("code").and_then(Value::as_str).map(str::to_owned)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                (def, list)
            })
            .unwrap_or_else(|| {
                let mut set = HashSet::new();
                set.insert("zh".to_owned());
                set.insert("en".to_owned());
                ("zh".to_owned(), set)
            });
            if let Ok(mut guard) = ui_lang_cache().lock() {
                guard.insert(manifest_path, (stamp, parsed.0.clone(), parsed.1.clone()));
            }
            parsed
        }
    };
    let raw = cookies
        .get(UI_LANG_COOKIE)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if !raw.is_empty() && allowed.contains(&raw) {
        raw
    } else {
        default_lang
    }
}

fn browser_transport_profile() -> &'static str {
    if let Ok(raw) = std::env::var("TOFU_PROXY_TRANSPORT_PROFILE") {
        let lower = raw.trim().to_ascii_lowercase();
        if lower == "direct" {
            return "direct";
        }
        if lower == "constrained-proxy" {
            return "constrained-proxy";
        }
    }
    if std::env::var("VSCODE_PROXY_URI")
        .ok()
        .is_some_and(|s| !s.trim().is_empty())
    {
        "constrained-proxy"
    } else {
        "direct"
    }
}

fn compute_push_session(headers: &HeaderMap) -> (String, Option<String>) {
    let cookies = parse_cookies(headers);
    let existing_nonce = cookies
        .get(PUSH_SESSION_COOKIE)
        .map(|s| s.trim())
        .filter(|s| {
            s.len() >= 16
                && s.len() <= 128
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
        .map(str::to_owned);
    let minted = if existing_nonce.is_none() {
        Some(random_hex(24).unwrap_or_else(|_| "00000000000000000000000000000000".to_owned()))
    } else {
        None
    };
    let nonce = existing_nonce
        .as_deref()
        .or(minted.as_deref())
        .unwrap_or("");
    let session_tok = cookies
        .get(SESSION_COOKIE)
        .map(String::as_str)
        .unwrap_or("");
    let secret = std::env::var("TOFU_PUSH_SECRET")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "tofu-native-push-proof".to_owned());
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(b"push-origin-proof:");
    mac.update(session_tok.as_bytes());
    mac.update(b":");
    mac.update(nonce.as_bytes());
    let proof = hex::encode(mac.finalize().into_bytes());
    (proof, minted)
}

fn boot_config_tag(entry: &str, push_origin_proof: &str, ui_lang: &str) -> String {
    let payload = serde_json::to_string(&json!({
        "entry": entry,
        "pushOriginProof": push_origin_proof,
        "uiLanguageHint": ui_lang,
        "viteBase": "static/vite/",
        "transportProfile": browser_transport_profile(),
    }))
    .unwrap_or_else(|_| "{}".to_owned());
    let safe = payload.replace('<', "\\u003c").replace('>', "\\u003e");
    format!("<script type=\"application/json\" id=\"tofu-boot-config\">{safe}</script>")
}

fn font_preload_basename(asset: &str) -> &str {
    let name = asset.rsplit('/').next().unwrap_or(asset);
    let Some((stem, _suffix)) = name.rsplit_once('.') else {
        return "";
    };
    stem.rsplit_once('-').map(|(base, _)| base).unwrap_or(stem)
}

fn font_mime_type(asset: &str) -> Option<&'static str> {
    let lower = asset.to_ascii_lowercase();
    if lower.ends_with(".woff2") {
        Some("font/woff2")
    } else if lower.ends_with(".woff") {
        Some("font/woff")
    } else if lower.ends_with(".ttf") {
        Some("font/ttf")
    } else if lower.ends_with(".otf") {
        Some("font/otf")
    } else {
        None
    }
}

type AuthoringEntriesCache = HashMap<PathBuf, (FileStamp, HashMap<String, String>)>;

fn authoring_entries_cache() -> &'static Mutex<AuthoringEntriesCache> {
    static CACHE: OnceLock<Mutex<AuthoringEntriesCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The manifest key the shell entry resolves to; shared with
/// [`crate::frontend_bundle`] so health measures the graph the renderer uses.
pub(crate) fn resolve_vite_entry_key(project_root: &Path, entry_name: &str) -> String {
    let authoring = project_root.join("frontend").join("authoring-inputs.json");
    let stamp = file_stamp(&authoring);
    let cached = authoring_entries_cache().lock().ok().and_then(|guard| {
        guard.get(&authoring).and_then(|(s, map)| {
            if *s == stamp {
                Some(map.get(entry_name).cloned())
            } else {
                None
            }
        })
    });
    if let Some(hit) = cached {
        if let Some(key) = hit {
            return key;
        }
    } else {
        let mut entries = HashMap::new();
        if let Ok(text) =
            read_regular_nofollow_to_string_bounded(&authoring, crate::MAX_NATIVE_JSON_BODY_BYTES)
        {
            if let Ok(val) = serde_json::from_str::<Value>(&text) {
                if let Some(obj) = val.get("entries").and_then(Value::as_object) {
                    for (k, v) in obj {
                        if let Some(s) = v.as_str() {
                            entries.insert(k.clone(), s.to_owned());
                        }
                    }
                }
            }
        }
        let found = entries.get(entry_name).cloned();
        if let Ok(mut guard) = authoring_entries_cache().lock() {
            guard.insert(authoring, (stamp, entries));
        }
        if let Some(key) = found {
            return key;
        }
    }
    match entry_name {
        "admin" => "frontend/src/admin.ts".to_owned(),
        "plugin" => "frontend/src/plugin.ts".to_owned(),
        "tradingReplay" => "frontend/src/trading-replays.ts".to_owned(),
        _ => "frontend/src/main.ts".to_owned(),
    }
}

type ViteFallbackWarnCache = HashMap<(PathBuf, String), String>;

fn vite_fallback_warn_cache() -> &'static Mutex<ViteFallbackWarnCache> {
    static CACHE: OnceLock<Mutex<ViteFallbackWarnCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn note_vite_fallback_warning(vite_dir: &Path, entry_key: &str, primary_error: &str) {
    let key = (vite_dir.to_path_buf(), entry_key.to_owned());
    let should_log = if let Ok(mut cache) = vite_fallback_warn_cache().lock() {
        if cache.get(&key).map(String::as_str) == Some(primary_error) {
            false
        } else {
            cache.insert(key, primary_error.to_owned());
            true
        }
    } else {
        true
    };
    if should_log {
        eprintln!(
            "[Pages] WARNING: primary Vite manifest unusable for entry '{entry_key}' ({primary_error}); falling back to static/vite/previous-manifest.json"
        );
    }
}

fn clear_vite_fallback_warning(vite_dir: &Path, entry_key: &str) {
    let key = (vite_dir.to_path_buf(), entry_key.to_owned());
    if let Ok(mut cache) = vite_fallback_warn_cache().lock() {
        cache.remove(&key);
    }
}

type ParsedManifestCache = HashMap<PathBuf, (FileStamp, Arc<serde_json::Map<String, Value>>)>;

fn parsed_manifest_cache() -> &'static Mutex<ParsedManifestCache> {
    static CACHE: OnceLock<Mutex<ParsedManifestCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn load_parsed_manifest(
    manifest_path: &Path,
) -> Result<Arc<serde_json::Map<String, Value>>, String> {
    let stamp = file_stamp(manifest_path);
    if stamp.is_some() {
        if let Ok(guard) = parsed_manifest_cache().lock() {
            if let Some((cached_stamp, parsed)) = guard.get(manifest_path) {
                if *cached_stamp == stamp {
                    return Ok(Arc::clone(parsed));
                }
            }
        }
    }
    let text =
        read_regular_nofollow_to_string_bounded(manifest_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
            .map_err(|e| format!("Vite manifest missing: {e}"))?;
    let manifest: serde_json::Map<String, Value> =
        serde_json::from_str(&text).map_err(|e| format!("Vite manifest invalid JSON: {e}"))?;
    let parsed = Arc::new(manifest);
    if stamp.is_some() {
        if let Ok(mut guard) = parsed_manifest_cache().lock() {
            guard.insert(manifest_path.to_path_buf(), (stamp, Arc::clone(&parsed)));
        }
    }
    Ok(parsed)
}

/// Validate one candidate manifest and render the shell's asset tags from it.
///
/// The single validator of "can this graph be served": the shell renderer calls
/// it for the published manifest and then for the fallback, and
/// [`crate::frontend_bundle`] calls it to name which of the two the process is
/// actually serving, so health and the rendered page cannot disagree.
///
/// Only the parsed manifest JSON is cached by `(mtime, len)`; live asset
/// existence on disk is verified on every call so a repaired or missing asset
/// graph is reflected immediately.
pub(crate) fn build_vite_asset_tags_from_manifest(
    vite_dir: &Path,
    manifest_path: &Path,
    entry_key: &str,
) -> Result<String, String> {
    let manifest = load_parsed_manifest(manifest_path)?;
    let entry = manifest
        .get(entry_key)
        .and_then(Value::as_object)
        .ok_or_else(|| format!("Vite manifest missing entry {entry_key}"))?;

    let mut seen: HashSet<String> = HashSet::new();
    let mut imports: Vec<String> = Vec::new();
    let mut styles: Vec<String> = Vec::new();
    let mut fonts: Vec<String> = Vec::new();

    fn visit(
        key: &str,
        entry_key: &str,
        manifest: &serde_json::Map<String, Value>,
        seen: &mut HashSet<String>,
        imports: &mut Vec<String>,
        styles: &mut Vec<String>,
        fonts: &mut Vec<String>,
    ) {
        if !seen.insert(key.to_owned()) {
            return;
        }
        let Some(row) = manifest.get(key).and_then(Value::as_object) else {
            return;
        };
        if let Some(imps) = row.get("imports").and_then(Value::as_array) {
            for imp in imps.iter().filter_map(Value::as_str) {
                visit(imp, entry_key, manifest, seen, imports, styles, fonts);
            }
        }
        if key != entry_key {
            if let Some(file) = row.get("file").and_then(Value::as_str) {
                if !imports.iter().any(|x| x == file) {
                    imports.push(file.to_owned());
                }
            }
        }
        if let Some(css_list) = row.get("css").and_then(Value::as_array) {
            for css in css_list.iter().filter_map(Value::as_str) {
                if !styles.iter().any(|x| x == css) {
                    styles.push(css.to_owned());
                }
            }
        }
        if let Some(assets) = row.get("assets").and_then(Value::as_array) {
            for asset in assets.iter().filter_map(Value::as_str) {
                if font_mime_type(asset).is_some()
                    && FONT_PRELOAD_BASENAMES.contains(&font_preload_basename(asset))
                    && !fonts.iter().any(|x| x == asset)
                {
                    fonts.push(asset.to_owned());
                }
            }
        }
    }

    visit(
        entry_key,
        entry_key,
        &manifest,
        &mut seen,
        &mut imports,
        &mut styles,
        &mut fonts,
    );
    let source = entry
        .get("file")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Vite entry {entry_key} missing file"))?;

    let entry_asset = tofu_bytes_util::path_norm::join_posix_rel(vite_dir, source);
    if !entry_asset.is_file() {
        return Err(format!(
            "Vite entry asset missing: {}",
            entry_asset.display()
        ));
    }
    for imp in &imports {
        let asset = tofu_bytes_util::path_norm::join_posix_rel(vite_dir, imp);
        if !asset.is_file() {
            return Err(format!("Vite imported asset missing: {}", asset.display()));
        }
    }
    for css in &styles {
        let asset = tofu_bytes_util::path_norm::join_posix_rel(vite_dir, css);
        if !asset.is_file() {
            return Err(format!(
                "Vite stylesheet asset missing: {}",
                asset.display()
            ));
        }
    }
    for font in &fonts {
        let asset = tofu_bytes_util::path_norm::join_posix_rel(vite_dir, font);
        if !asset.is_file() {
            return Err(format!("Vite font asset missing: {}", asset.display()));
        }
    }

    let mut tags = Vec::new();
    for font in &fonts {
        if let Some(mime) = font_mime_type(font) {
            tags.push(format!(
                "<link rel=\"preload\" as=\"font\" type=\"{mime}\" crossorigin href=\"static/vite/{}\">",
                html_escape_attr(font)
            ));
        }
    }
    for css in &styles {
        tags.push(format!(
            "<link rel=\"stylesheet\" href=\"static/vite/{}\">",
            html_escape_attr(css)
        ));
    }
    for imp in &imports {
        tags.push(format!(
            "<link rel=\"modulepreload\" href=\"static/vite/{}\">",
            html_escape_attr(imp)
        ));
    }
    // Preload the main application shell dynamic chunk when present on disk so
    // the browser fetches it in parallel with `main-*.js` instead of waiting
    // for module evaluation to discover the dynamic import.
    if let Some(dyn_imports) = entry.get("dynamicImports").and_then(Value::as_array) {
        for dyn_key in dyn_imports.iter().filter_map(Value::as_str) {
            let Some(file) = manifest
                .get(dyn_key)
                .and_then(Value::as_object)
                .and_then(|row| row.get("file"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            if file.contains("_application-")
                && !imports.iter().any(|x| x == file)
                && tofu_bytes_util::path_norm::join_posix_rel(vite_dir, file).is_file()
            {
                tags.push(format!(
                    "<link rel=\"modulepreload\" href=\"static/vite/{}\">",
                    html_escape_attr(file)
                ));
            }
        }
    }
    tags.push(format!(
        "<script type=\"module\" src=\"static/vite/{}\"></script>",
        html_escape_attr(source)
    ));
    Ok(tags.join("\n"))
}

fn build_vite_asset_tags(project_root: &Path, entry_name: &str) -> Result<String, String> {
    let vite_dir = project_root.join("static").join("vite");
    let entry_key = resolve_vite_entry_key(project_root, entry_name);
    let primary_path = vite_dir.join("manifest.json");
    match build_vite_asset_tags_from_manifest(&vite_dir, &primary_path, &entry_key) {
        Ok(tags) => {
            clear_vite_fallback_warning(&vite_dir, &entry_key);
            Ok(tags)
        }
        Err(primary_err) => {
            let fallback_path = vite_dir.join("previous-manifest.json");
            if fallback_path.is_file() {
                if let Ok(fallback_tags) =
                    build_vite_asset_tags_from_manifest(&vite_dir, &fallback_path, &entry_key)
                {
                    note_vite_fallback_warning(&vite_dir, &entry_key, &primary_err);
                    return Ok(fallback_tags);
                }
            }
            Err(primary_err)
        }
    }
}

type CssTagCache = HashMap<PathBuf, (SystemTime, u64, String, PathBuf)>;

fn css_tag_cache() -> &'static Mutex<CssTagCache> {
    static CACHE: OnceLock<Mutex<CssTagCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn write_public_asset_if_absent(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;

    match std::fs::symlink_metadata(path) {
        Ok(_) => return Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let Some(parent) = path.parent() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "asset path has no parent",
        ));
    };
    let open_new = |target: &Path| -> std::io::Result<std::fs::File> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o644).custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC).bits() as i32,
            );
        }
        opts.open(target)
    };
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("asset");
    let nonce = random_hex(8).unwrap_or_else(|_| format!("{}", std::process::id()));
    let tmp_path = parent.join(format!(".{name}.{nonce}.tmp"));
    let mut tmp = open_new(&tmp_path)?;
    if let Err(err) = tmp.write_all(bytes) {
        drop(tmp);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(tmp);
    let link_res = std::fs::hard_link(&tmp_path, path);
    let _ = std::fs::remove_file(&tmp_path);
    match link_res {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(_) => match open_new(path) {
            Ok(mut file) => {
                if let Err(err) = file.write_all(bytes) {
                    drop(file);
                    let _ = std::fs::remove_file(path);
                    return Err(err);
                }
                Ok(())
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(err) => Err(err),
        },
    }
}

fn css_link_tag(project_root: &Path, stem: &str) -> String {
    let static_dir = project_root.join("static");
    let src_path = static_dir.join(format!("{stem}.css"));
    let stamp = file_stamp(&src_path);
    if let Some((mtime, len)) = stamp {
        if let Ok(cache) = css_tag_cache().lock() {
            if let Some((c_mtime, c_len, tag, hashed_path)) = cache.get(&src_path) {
                if *c_mtime == mtime
                    && *c_len == len
                    && std::fs::symlink_metadata(hashed_path).is_ok_and(|m| m.file_type().is_file())
                {
                    return tag.clone();
                }
            }
        }
    }
    let Ok(bytes) = read_regular_nofollow_bounded(&src_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
    else {
        return format!("<link rel=\"stylesheet\" href=\"static/{stem}.css\">");
    };
    let hash = &sha256_hex(&bytes)[..8];
    let hashed_name = format!("{stem}-{hash}.css");
    let hashed_path = static_dir.join(&hashed_name);
    let _ = write_public_asset_if_absent(&hashed_path, &bytes);
    let tag = format!("<link rel=\"stylesheet\" href=\"static/{hashed_name}\">");
    if let Some((mtime, len)) = stamp {
        if let Ok(mut cache) = css_tag_cache().lock() {
            cache.insert(src_path, (mtime, len, tag.clone(), hashed_path));
        }
    }
    tag
}

fn replace_stylesheet_link(html: &str, stem: &str, replacement: &str) -> String {
    let prefix = format!("<link rel=\"stylesheet\" href=\"static/{stem}.css");
    let Some(start) = html.find(&prefix) else {
        return html.to_owned();
    };
    let Some(gt_rel) = html[start..].find("\">") else {
        return html.to_owned();
    };
    let end = start + gt_rel + 2;
    let mut out = String::with_capacity(html.len() + replacement.len());
    out.push_str(&html[..start]);
    out.push_str(replacement);
    out.push_str(&html[end..]);
    out
}

fn strip_opensource_experiments_tab(mut html: String) -> String {
    let opensource = std::env::var("TOFU_OPENSOURCE_BUILD").unwrap_or_else(|_| "1".to_owned());
    if !matches!(
        opensource.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    ) {
        return html;
    }
    // Strip `<button class="settings-tab" data-tab="experiments" ...>...</button>\n?`
    let needle = "<button class=\"settings-tab\" data-tab=\"experiments\"";
    if let Some(btn_pos) = html.find(needle) {
        let line_start = html[..btn_pos].rfind('\n').map(|i| i + 1).unwrap_or(0);
        if html[line_start..btn_pos]
            .bytes()
            .all(|b| b == b' ' || b == b'\t')
        {
            if let Some(close_rel) = html[btn_pos..].find("</button>") {
                let mut end = btn_pos + close_rel + "</button>".len();
                if html.as_bytes().get(end) == Some(&b'\n') {
                    end += 1;
                }
                html.replace_range(line_start..end, "");
            }
        }
    }
    // Strip `<!-- SETTINGS_PANEL:experiments -->\n?`
    let marker = "<!-- SETTINGS_PANEL:experiments -->";
    if let Some(mpos) = html.find(marker) {
        let line_start = html[..mpos].rfind('\n').map(|i| i + 1).unwrap_or(0);
        if html[line_start..mpos]
            .bytes()
            .all(|b| b == b' ' || b == b'\t')
        {
            let mut end = mpos + marker.len();
            while matches!(html.as_bytes().get(end), Some(b' ' | b'\t')) {
                end += 1;
            }
            if html.as_bytes().get(end) == Some(&b'\n') {
                end += 1;
            }
            html.replace_range(line_start..end, "");
        }
    }
    html
}

fn inject_named_markers_tracked(
    mut html: String,
    prefix: &str,
    dir: &Path,
    tracked: &mut Vec<(PathBuf, FileStamp)>,
) -> String {
    let mut search_from = 0;
    while let Some(rel_start) = html[search_from..].find("<!--") {
        let start = search_from + rel_start;
        let Some(rel_end) = html[start..].find("-->") else {
            break;
        };
        let end = start + rel_end + 3;
        let inner = html[start + 4..end - 3].trim();
        if let Some(name) = inner.strip_prefix(prefix) {
            let valid = !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
            if valid {
                let frag_path = dir.join(format!("{name}.html"));
                let stamp = file_stamp(&frag_path);
                tracked.push((frag_path.clone(), stamp));
                if let Ok(content) = read_regular_nofollow_to_string_bounded(
                    &frag_path,
                    crate::MAX_NATIVE_JSON_BODY_BYTES,
                ) {
                    let trimmed = content.trim_end_matches('\n');
                    html.replace_range(start..end, trimmed);
                    search_from = start + trimmed.len();
                    continue;
                }
            }
        }
        search_from = end;
    }
    html
}

struct CachedIndexTemplate {
    opensource_build: bool,
    tracked_files: Vec<(PathBuf, FileStamp)>,
    assembled: Arc<str>,
}

fn index_template_cache() -> &'static Mutex<HashMap<PathBuf, CachedIndexTemplate>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedIndexTemplate>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn is_opensource_build_enabled() -> bool {
    let opensource = std::env::var("TOFU_OPENSOURCE_BUILD").unwrap_or_else(|_| "1".to_owned());
    matches!(
        opensource.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Assemble `index.html` + all `APPLICATION_SHELL_FRAGMENT:*` and
/// `SETTINGS_PANEL:*` fragments once and reuse the assembled shell across
/// requests while every participating file's `(mtime, len)` stamp is unchanged.
fn load_assembled_index_template(project_root: &Path) -> Result<Arc<str>, String> {
    let index_path = project_root.join("index.html");
    let opensource_build = is_opensource_build_enabled();
    if let Ok(guard) = index_template_cache().lock() {
        if let Some(entry) = guard.get(&index_path) {
            if entry.opensource_build == opensource_build
                && entry
                    .tracked_files
                    .iter()
                    .all(|(path, stamp)| file_stamp(path) == *stamp)
            {
                return Ok(Arc::clone(&entry.assembled));
            }
        }
    }

    let mut tracked_files = vec![(index_path.clone(), file_stamp(&index_path))];
    let mut html =
        read_regular_nofollow_to_string_bounded(&index_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
            .map_err(|e| format!("Failed to read index.html: {e}"))?;
    if html.matches(APP_ASSET_MARKER).count() != 1 {
        return Err("index.html must contain exactly one app asset marker".to_owned());
    }
    let bundled_frags_dir = project_root
        .join("static")
        .join("application-shell")
        .join("fragments");
    let source_frags_dir = project_root
        .join("frontend")
        .join("src")
        .join("application-shell")
        .join("fragments");
    // Lean prebuilt bundles intentionally omit `frontend/src` and stage these
    // fragments under `static/application-shell/fragments/` instead.
    let app_frags_dir = if bundled_frags_dir.is_dir() {
        bundled_frags_dir
    } else {
        source_frags_dir
    };
    html = inject_named_markers_tracked(
        html,
        "APPLICATION_SHELL_FRAGMENT:",
        &app_frags_dir,
        &mut tracked_files,
    );
    html = strip_opensource_experiments_tab(html);
    let panels_dir = project_root.join("static").join("settings_panels");
    html = inject_named_markers_tracked(html, "SETTINGS_PANEL:", &panels_dir, &mut tracked_files);

    let assembled: Arc<str> = Arc::from(html);
    if let Ok(mut guard) = index_template_cache().lock() {
        guard.insert(
            index_path,
            CachedIndexTemplate {
                opensource_build,
                tracked_files,
                assembled: Arc::clone(&assembled),
            },
        );
    }
    Ok(assembled)
}

fn frontend_unavailable_response(method: &Method) -> Response<BoxBody> {
    let html = "<!doctype html><meta charset=\"utf-8\"><title>Frontend unavailable</title>\
                <h1>Frontend build unavailable</h1><p>Run npm run build:frontend and restart.</p>";
    let bytes = html.as_bytes();
    let body = if *method == Method::HEAD {
        full_body(Bytes::new())
    } else {
        full_body(Bytes::from_static(bytes))
    };
    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
    resp.headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from(bytes.len()));
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/// Verify the application shell that `/` serves: the index carries exactly one
/// asset marker, the Vite manifest resolves the main entry, and the referenced
/// JavaScript file exists. A live process with an incomplete shell is not a
/// usable application, so readiness must fail before the manager marks it
/// ready.
pub(crate) fn application_shell_health(project_root: &Path) -> Result<(), String> {
    let index = read_regular_nofollow_to_string_bounded(
        &project_root.join("index.html"),
        crate::MAX_NATIVE_JSON_BODY_BYTES,
    )
    .map_err(|error| format!("index.html: {error}"))?;
    if index.matches(APP_ASSET_MARKER).count() != 1 {
        return Err("index.html must contain exactly one app asset marker".to_owned());
    }
    let tags = build_vite_asset_tags(project_root, "main")?;
    let source = tags
        .split("src=\"static/vite/")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .filter(|source| !source.is_empty())
        .ok_or_else(|| "Vite entry has no script source".to_owned())?;
    let asset = project_root.join("static").join("vite").join(source);
    if !asset.is_file() {
        return Err(format!("Vite entry asset missing: {}", asset.display()));
    }
    // A shell whose `APPLICATION_SHELL_FRAGMENT:*` fragments could not be read
    // still contains unresolved marker comments; fail closed instead of serving
    // a degraded page where lazy workspaces (`#/world`, etc.) cannot mount.
    let assembled = load_assembled_index_template(project_root)?;
    if assembled.contains("APPLICATION_SHELL_FRAGMENT:") {
        return Err(
            "application shell has unresolved APPLICATION_SHELL_FRAGMENT markers".to_owned(),
        );
    }
    Ok(())
}

fn resolve_vite_manifest_asset(project_root: &Path, manifest_key: &str) -> Option<String> {
    let vite_dir = project_root.join("static").join("vite");
    for candidate in ["manifest.json", "previous-manifest.json"] {
        let manifest_path = vite_dir.join(candidate);
        let Ok(manifest) = load_parsed_manifest(&manifest_path) else {
            continue;
        };
        let Some(file) = manifest
            .get(manifest_key)
            .and_then(Value::as_object)
            .and_then(|row| row.get("file"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        if !file.is_empty() && !file.contains("..") && vite_dir.join(file).is_file() {
            return Some(format!("static/vite/{file}"));
        }
    }
    None
}

fn render_index_html_sync(
    project_root: &Path,
    ui_lang: &str,
    push_proof: &str,
) -> Result<String, String> {
    let vite_tag = build_vite_asset_tags(project_root, "main")?;
    let template = load_assembled_index_template(project_root)?;
    let boot_tag = boot_config_tag("main", push_proof, ui_lang);
    let i18n_preload = {
        let key = format!("frontend/src/i18n/generated/{ui_lang}.generated.json");
        if let Some(asset_href) = resolve_vite_manifest_asset(project_root, &key) {
            format!(
                "<link rel=\"preload\" as=\"fetch\" crossorigin href=\"{}\">\n",
                html_escape_attr(&asset_href)
            )
        } else {
            String::new()
        }
    };
    let assets = format!("{boot_tag}\n{i18n_preload}{vite_tag}\n");
    let html = template.replacen(APP_ASSET_MARKER, &assets, 1);

    let styles_tag = css_link_tag(project_root, "styles");
    let html = replace_stylesheet_link(&html, "styles", &styles_tag);
    let integration_tag = css_link_tag(project_root, "project-integration");
    Ok(replace_stylesheet_link(
        &html,
        "project-integration",
        &integration_tag,
    ))
}

fn admin_template_cache() -> &'static Mutex<HashMap<PathBuf, (FileStamp, Arc<str>)>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (FileStamp, Arc<str>)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn load_admin_template(project_root: &Path) -> Result<Arc<str>, String> {
    let admin_path = project_root.join("static").join("admin.html");
    let stamp = file_stamp(&admin_path);
    if stamp.is_some() {
        if let Ok(guard) = admin_template_cache().lock() {
            if let Some((cached_stamp, cached_html)) = guard.get(&admin_path) {
                if *cached_stamp == stamp {
                    return Ok(Arc::clone(cached_html));
                }
            }
        }
    }
    let html =
        read_regular_nofollow_to_string_bounded(&admin_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
            .map_err(|e| format!("Failed to read static/admin.html: {e}"))?;
    if html.matches(ADMIN_ASSET_MARKER).count() != 1 {
        return Err("admin.html must contain exactly one app asset marker".to_owned());
    }
    let cached: Arc<str> = Arc::from(html);
    if stamp.is_some() {
        if let Ok(mut guard) = admin_template_cache().lock() {
            guard.insert(admin_path, (stamp, Arc::clone(&cached)));
        }
    }
    Ok(cached)
}

fn render_admin_html_sync(
    project_root: &Path,
    ui_lang: &str,
    push_proof: &str,
) -> Result<String, String> {
    let vite_tag = build_vite_asset_tags(project_root, "admin")?;
    let template = load_admin_template(project_root)?;
    let boot_tag = boot_config_tag("admin", push_proof, ui_lang);
    let assets = format!("{boot_tag}\n{vite_tag}\n");
    Ok(template.replacen(ADMIN_ASSET_MARKER, &assets, 1))
}

fn render_trading_html_sync(
    project_root: &Path,
    ui_lang: &str,
    push_proof: &str,
) -> Result<String, String> {
    let tags = build_vite_asset_tags(project_root, "tradingReplay")?;
    let styles = css_link_tag(project_root, "styles");
    let template =
        include_str!("../../../../../frontend/src/application-shell/trading-replays.html");
    let boot = boot_config_tag("tradingReplay", push_proof, ui_lang);
    Ok(template.replacen(
        TRADING_ASSET_MARKER,
        &format!("{boot}\n{styles}\n{tags}\n"),
        1,
    ))
}

fn html_page_response(
    method: &Method,
    request_headers: &HeaderMap,
    html: String,
    minted_nonce: Option<String>,
    with_crash_reporting: bool,
) -> Response<BoxBody> {
    let raw_bytes = html.into_bytes();
    let (wire_bytes, is_gzip) = if accepts_gzip(request_headers) {
        if let Some(gz) = gzip_if_smaller(&raw_bytes) {
            (gz, true)
        } else {
            (Bytes::from(raw_bytes), false)
        }
    } else {
        (Bytes::from(raw_bytes), false)
    };
    let len = wire_bytes.len();
    let body = if *method == Method::HEAD {
        full_body(Bytes::new())
    } else {
        full_body(wire_bytes)
    };
    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from(len));
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp.headers_mut()
        .insert(VARY, HeaderValue::from_static("Accept-Encoding"));
    if is_gzip {
        resp.headers_mut()
            .insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    if with_crash_reporting {
        resp.headers_mut().insert(
            HeaderName::from_static("reporting-endpoints"),
            HeaderValue::from_static("crash-reporting=\"api/v4/client/browser-reports\""),
        );
        resp.headers_mut().insert(
            HeaderName::from_static("document-policy"),
            HeaderValue::from_static("include-js-call-stacks-in-crash-reports"),
        );
    }
    if let Some(nonce) = minted_nonce {
        let cookie = format!(
            "{PUSH_SESSION_COOKIE}={nonce}; Max-Age={SESSION_COOKIE_MAX_AGE}; HttpOnly; Path=/; SameSite=Strict"
        );
        if let Ok(hv) = HeaderValue::from_str(&cookie) {
            resp.headers_mut().append(SET_COOKIE, hv);
        }
    }
    resp
}

async fn resolve_checkout_root_async(routes: &NativeRoutes) -> PathBuf {
    let root = routes.project_root();
    let has_index = tokio::fs::metadata(root.join("index.html"))
        .await
        .is_ok_and(|m| m.is_file());
    if has_index
        || tokio::fs::metadata(root.join("static"))
            .await
            .is_ok_and(|m| m.is_dir())
    {
        return root;
    }
    std::env::current_dir().unwrap_or(root)
}

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    // Pre-auth retired API majors (426) for any HTTP method when NativeRoutes is active.
    if let Some(resp) = retired_api_major_response(method, path, request_id) {
        return Some(resp);
    }

    if !matches!(method, &Method::GET | &Method::HEAD) {
        return None;
    }

    let root = resolve_checkout_root_async(routes).await;
    match path {
        "/" | "/index.html" => {
            let cookies = parse_cookies(headers);
            let (push_proof, minted_nonce) = compute_push_session(headers);
            let root_clone = root.clone();
            let rendered = crate::spawn_blocking(move || {
                let ui_lang = resolve_ui_lang(&root_clone, &cookies);
                render_index_html_sync(&root_clone, &ui_lang, &push_proof)
            })
            .await;
            match rendered {
                Ok(Ok(html)) => Some(html_page_response(
                    method,
                    headers,
                    html,
                    minted_nonce,
                    true,
                )),
                _ => {
                    // Fallback to raw pre-rendered index.html if present without marker
                    let idx = root.join("index.html");
                    if let Ok(Ok(raw)) = crate::spawn_blocking(move || {
                        read_regular_nofollow_to_string_bounded(
                            &idx,
                            crate::MAX_NATIVE_JSON_BODY_BYTES,
                        )
                    })
                    .await
                    {
                        if !raw.contains(APP_ASSET_MARKER) {
                            return Some(html_page_response(
                                method,
                                headers,
                                raw,
                                minted_nonce,
                                true,
                            ));
                        }
                    }
                    Some(frontend_unavailable_response(method))
                }
            }
        }
        "/admin" | "/admin/" => {
            let cookies = parse_cookies(headers);
            let (push_proof, minted_nonce) = compute_push_session(headers);
            let root_clone = root.clone();
            let rendered = crate::spawn_blocking(move || {
                let ui_lang = resolve_ui_lang(&root_clone, &cookies);
                render_admin_html_sync(&root_clone, &ui_lang, &push_proof)
            })
            .await;
            match rendered {
                Ok(Ok(html)) => Some(html_page_response(
                    method,
                    headers,
                    html,
                    minted_nonce,
                    false,
                )),
                _ => Some(frontend_unavailable_response(method)),
            }
        }
        "/trading.html" => {
            let cookies = parse_cookies(headers);
            let (push_proof, minted_nonce) = compute_push_session(headers);
            let rendered = crate::spawn_blocking(move || {
                let ui_lang = resolve_ui_lang(&root, &cookies);
                render_trading_html_sync(&root, &ui_lang, &push_proof)
            })
            .await;
            match rendered {
                Ok(Ok(html)) => Some(html_page_response(
                    method,
                    headers,
                    html,
                    minted_nonce,
                    false,
                )),
                _ => Some(frontend_unavailable_response(method)),
            }
        }
        "/login" | "/login/" | "/signup" | "/signup/" => {
            let file = root.join("static").join("login.html");
            if tokio::fs::metadata(&file).await.is_ok_and(|m| m.is_file()) {
                return Some(
                    serve_conditional_file(
                        method,
                        headers,
                        &file,
                        "text/html; charset=utf-8",
                        "no-store",
                        &[],
                        "Not found",
                        path,
                        request_id,
                    )
                    .await,
                );
            }
            Some(html_page_response(
                method,
                headers,
                "<!doctype html><meta charset=\"utf-8\"><title>Sign in</title>".to_owned(),
                None,
                false,
            ))
        }
        "/dashboard" | "/dashboard/" => {
            let file = root.join("static").join("dashboard.html");
            if tokio::fs::metadata(&file).await.is_ok_and(|m| m.is_file()) {
                return Some(
                    serve_conditional_file(
                        method,
                        headers,
                        &file,
                        "text/html; charset=utf-8",
                        "public, max-age=43200",
                        &[],
                        "Not found",
                        path,
                        request_id,
                    )
                    .await,
                );
            }
            Some(html_page_response(
                method,
                headers,
                "<!doctype html><meta charset=\"utf-8\"><title>Dashboard</title>".to_owned(),
                None,
                false,
            ))
        }
        "/favicon.ico" | "/favicon.svg" => {
            let asset = crate::favicon_asset(path);
            for relative in asset.candidates {
                let file = root.join("static").join(relative);
                if tokio::fs::metadata(&file).await.is_ok_and(|m| m.is_file()) {
                    return Some(
                        serve_conditional_file(
                            method,
                            headers,
                            &file,
                            asset.content_type,
                            "public, max-age=86400",
                            &[],
                            "Not found",
                            path,
                            request_id,
                        )
                        .await,
                    );
                }
            }
            Some(serve_bytes(
                method,
                headers,
                Bytes::from_static(asset.embedded),
                StaticOptions {
                    content_type: Some(HeaderValue::from_static(asset.content_type)),
                    cache_control: "public, max-age=86400",
                    is_font: false,
                    advertise_accept_ranges: false,
                    cache_representation: true,
                },
            ))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_in_page_offers_a_local_login_instead_of_file_instructions() {
        let html =
            private_index_unauthorized_html(Some("tofu_admin_abc123"), AuthMode::Private, true);
        assert!(html.contains("Open Tofu on this device"));
        assert!(html.contains("/?token=tofu_admin_abc123"));
        assert!(!html.contains(".first_run_token"));
        assert!(!html.contains("data/config"));
    }

    #[test]
    fn remote_private_page_never_embeds_a_token() {
        let html = private_index_unauthorized_html(None, AuthMode::Private, false);
        assert!(!html.contains("/?token="));
        assert!(html.contains("Go to sign in"));
        assert!(html.contains("owner account"));
    }

    #[test]
    fn remote_open_mode_explains_the_loopback_boundary_without_a_token() {
        let html = private_index_unauthorized_html(None, AuthMode::Open, false);
        assert!(html.contains("open"));
        assert!(html.contains("limited to this machine"));
        assert!(html.contains("owner account"));
        assert!(!html.contains("?token="));
    }

    #[test]
    fn browser_navigation_redirects_to_the_graphical_login_page() {
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::ACCEPT,
            HeaderValue::from_static("text/html,application/xhtml+xml"),
        );
        let response = browser_login_redirect(&Method::GET, &headers).expect("html redirect");
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers().get(http::header::LOCATION).unwrap(),
            "/login?next=%2F"
        );
        assert!(browser_login_redirect(&Method::POST, &headers).is_none());
        headers.insert(
            http::header::ACCEPT,
            HeaderValue::from_static("application/json"),
        );
        assert!(browser_login_redirect(&Method::GET, &headers).is_none());
    }

    #[tokio::test]
    async fn login_page_is_the_graphical_owner_auth_entry() {
        use crate::auth::AuthContext;
        use crate::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
        use crate::storage_auth::{AuthError, AuthGate, CredentialValidator};
        use crate::{serve, Config, FrontHost};
        use http_body_util::BodyExt;
        use hyper_util::rt::TokioIo;
        use serde_json::Map;
        use tokio::net::{TcpListener, TcpStream};

        struct RejectAllValidator;
        impl CredentialValidator for RejectAllValidator {
            fn validate(&self, _token: &str) -> Result<Option<AuthContext>, AuthError> {
                Ok(None)
            }
        }

        struct NoopPagesStore;
        impl ApiStoragePort for NoopPagesStore {
            fn query(
                &self,
                _operation: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }

            fn command(
                &self,
                _operation: &str,
                _payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }
        }

        let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .canonicalize()
            .expect("workspace root");
        let temp_data = tempfile::tempdir().expect("temp data dir");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let routes = NativeRoutes::with_store(Arc::new(NoopPagesStore))
            .with_project_root(&repo_root)
            .with_data_dir(temp_data.path());
        let gate = Arc::new(AuthGate::with_policy(
            Arc::new(RejectAllValidator),
            AuthMode::Private,
            false,
        ));
        let host = FrontHost::new(Config {
            listen: addr,
            static_root: repo_root.join("static"),
            index_file: repo_root.join("index.html"),
        })
        .expect("front host")
        .with_auth(gate)
        .with_native_routes(routes);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let server = crate::spawn_task(async move {
            let _ = serve(listener, host, shutdown_rx).await;
        });

        let send = |method: Method, uri: &'static str, accept: Option<&'static str>| async move {
            let stream = TcpStream::connect(addr).await.expect("connect");
            let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
                .await
                .expect("handshake");
            crate::spawn_task(async move {
                let _ = conn.await;
            });
            let mut builder = http::Request::builder()
                .method(method)
                .uri(uri)
                .header(http::header::HOST, "localhost");
            if let Some(accept) = accept {
                builder = builder.header(http::header::ACCEPT, accept);
            }
            let req = builder
                .body(http_body_util::Empty::<Bytes>::new())
                .expect("request");
            let resp = sender.send_request(req).await.expect("send request");
            let (parts, body) = resp.into_parts();
            let bytes = body.collect().await.expect("collect body").to_bytes();
            (parts, bytes)
        };

        // 1. Unauthenticated GET /login serves 200 OK with exact HTML/no-store headers and owner auth forms.
        let (parts, body) = send(Method::GET, "/login", Some("text/html")).await;
        assert_eq!(parts.status, StatusCode::OK);
        assert_eq!(
            parts
                .headers
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(
            parts
                .headers
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert!(
            parts
                .headers
                .get("x-request-id")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|id| !id.is_empty()),
            "login response must carry x-request-id"
        );
        assert_eq!(
            parts
                .headers
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<usize>().ok()),
            Some(body.len())
        );
        let html = std::str::from_utf8(&body).expect("utf-8 login html");
        for marker in [
            "<meta name=\"robots\" content=\"noindex, nofollow\">",
            "id=\"setupForm\"",
            "id=\"loginForm\"",
            "id=\"tokenInput\"",
            "/api/v4/users/signup",
            "/api/v4/users/login",
            "/api/v4/auth/mode",
        ] {
            assert!(html.contains(marker), "missing {marker}");
        }
        assert!(!html.contains("Tofu Relay"));
        assert!(!html.contains("first_run_token"));

        // 2. HEAD /login matches headers and Content-Length with an empty body.
        let (head_parts, head_body) = send(Method::HEAD, "/login", Some("text/html")).await;
        assert_eq!(head_parts.status, StatusCode::OK);
        assert_eq!(
            head_parts
                .headers
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(
            head_parts
                .headers
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            head_parts
                .headers
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<usize>().ok()),
            Some(body.len())
        );
        assert!(head_body.is_empty());

        // 3. GET /signup serves the same graphical owner auth entry unauthenticated.
        let (signup_parts, signup_body) = send(Method::GET, "/signup", Some("text/html")).await;
        assert_eq!(signup_parts.status, StatusCode::OK);
        assert_eq!(
            signup_parts
                .headers
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(signup_body, body);

        // 4. Unauthenticated browser navigation to / in Private mode redirects to /login?next=%2F.
        let (root_parts, _) = send(Method::GET, "/", Some("text/html,application/xhtml+xml")).await;
        assert_eq!(root_parts.status, StatusCode::SEE_OTHER);
        assert_eq!(
            root_parts
                .headers
                .get(http::header::LOCATION)
                .and_then(|v| v.to_str().ok()),
            Some("/login?next=%2F")
        );
        assert_eq!(
            root_parts
                .headers
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        let _ = shutdown_tx.send(());
        let _ = server.await;
    }
}

#[cfg(test)]
mod trading_replay_page_tests {
    use super::render_trading_html_sync;
    use serde_json::json;

    #[test]
    fn trading_shell_loads_its_published_entry_relative_to_the_app_mount() {
        let root = tempfile::tempdir().unwrap();
        let assets = root.path().join("static/vite/assets");
        std::fs::create_dir_all(&assets).unwrap();
        std::fs::write(assets.join("trading-replays.js"), "export {};").unwrap();
        let manifest = json!({
            "frontend/src/trading-replays.ts":{
                "file":"assets/trading-replays.js", "isEntry":true,
            },
        });
        std::fs::write(
            root.path().join("static/vite/manifest.json"),
            manifest.to_string(),
        )
        .unwrap();
        let html = render_trading_html_sync(root.path(), "en", "fixture-proof").unwrap();
        assert!(html.contains("id=\"tradingReplayQuery\""));
        assert!(html.contains("src=\"static/vite/assets/trading-replays.js\""));
        assert!(html.contains("\"pushOriginProof\":\"fixture-proof\""));
        assert!(!html.contains("TOFU_TRADING_ASSETS"));
    }

    #[test]
    fn css_link_tag_caches_by_mtime_and_invalidates_on_stylesheet_change() {
        let root = tempfile::tempdir().unwrap();
        let static_dir = root.path().join("static");
        std::fs::create_dir_all(&static_dir).unwrap();
        let css_path = static_dir.join("styles.css");
        std::fs::write(&css_path, "body{color:red}").unwrap();

        let first = super::css_link_tag(root.path(), "styles");
        let second = super::css_link_tag(root.path(), "styles");
        assert_eq!(first, second);
        assert!(first.contains("static/styles-"));

        std::fs::write(&css_path, "body{color:blue;background:white}").unwrap();
        let updated = super::css_link_tag(root.path(), "styles");
        assert_ne!(first, updated);
        assert!(updated.contains("static/styles-"));
    }

    #[test]
    fn render_index_html_hashes_non_vite_stylesheet_links() {
        let root = tempfile::tempdir().expect("tempdir");
        let static_dir = root.path().join("static");
        let assets_dir = static_dir.join("vite/assets");
        std::fs::create_dir_all(&assets_dir).unwrap();
        std::fs::write(static_dir.join("styles.css"), "body{color:red}").unwrap();
        std::fs::write(
            static_dir.join("project-integration.css"),
            ".integration{color:blue}",
        )
        .unwrap();
        std::fs::write(assets_dir.join("main-TEST01.js"), "export {};").unwrap();
        std::fs::write(
            static_dir.join("vite/manifest.json"),
            r#"{
                "frontend/src/main.ts": {"file": "assets/main-TEST01.js", "isEntry": true}
            }"#,
        )
        .unwrap();
        std::fs::write(
            root.path().join("index.html"),
            "<!doctype html><html><head>\
             <link rel=\"stylesheet\" href=\"static/styles.css?v=0.19.4\">\
             <link rel=\"stylesheet\" href=\"static/project-integration.css?v=0.19.4\">\
             <!-- TOFU_APP_ASSETS --></head><body></body></html>",
        )
        .unwrap();

        let html = super::render_index_html_sync(root.path(), "en", "proof").expect("render index");
        assert!(html.contains("static/styles-"), "{html}");
        assert!(html.contains("static/project-integration-"), "{html}");
        assert!(!html.contains("?v=0.19.4"), "{html}");
    }

    #[test]
    fn prebuilt_bundle_assembles_shell_from_static_fragments_and_fails_closed_if_missing() {
        let root = tempfile::tempdir().expect("tempdir");
        let static_dir = root.path().join("static");
        let assets_dir = static_dir.join("vite/assets");
        std::fs::create_dir_all(&assets_dir).unwrap();
        std::fs::create_dir_all(static_dir.join("styles.css").parent().unwrap()).unwrap();
        std::fs::write(static_dir.join("styles.css"), "body{color:red}").unwrap();
        std::fs::write(
            static_dir.join("project-integration.css"),
            ".integration{color:blue}",
        )
        .unwrap();
        std::fs::write(assets_dir.join("main-TEST01.js"), "export {};").unwrap();
        std::fs::write(
            static_dir.join("vite/manifest.json"),
            r#"{
                "frontend/src/main.ts": {"file": "assets/main-TEST01.js", "isEntry": true}
            }"#,
        )
        .unwrap();
        std::fs::write(
            root.path().join("index.html"),
            "<!doctype html><html><head>\
             <link rel=\"stylesheet\" href=\"static/styles.css\">\
             <link rel=\"stylesheet\" href=\"static/project-integration.css\">\
             <!-- TOFU_APP_ASSETS --></head><body>\
             <!-- APPLICATION_SHELL_FRAGMENT:world_workspace -->\
             </body></html>",
        )
        .unwrap();

        // Prebuilt bundle has NO `frontend/` directory: fragments ship under static/.
        let bundled_frag = static_dir.join("application-shell/fragments/world_workspace.html");
        std::fs::create_dir_all(bundled_frag.parent().unwrap()).unwrap();
        std::fs::write(&bundled_frag, "<div id=\"worldPageContainer\"></div>\n").unwrap();

        assert_eq!(super::application_shell_health(root.path()), Ok(()));
        let assembled = super::load_assembled_index_template(root.path()).expect("assembled");
        assert!(
            assembled.contains("id=\"worldPageContainer\""),
            "{assembled}"
        );
        assert!(!assembled.contains("APPLICATION_SHELL_FRAGMENT:"));

        // Removing the fragment (e.g. incomplete install) must fail shell health closed.
        std::fs::remove_file(&bundled_frag).unwrap();
        assert!(super::application_shell_health(root.path()).is_err());
    }

    #[tokio::test]
    async fn missing_primary_vite_entry_fails_closed_503_without_fallback_and_serves_200_with_valid_previous_manifest(
    ) {
        use crate::routes::pages::{application_shell_health, handle, render_index_html_sync};
        use crate::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
        use http::{HeaderMap, Method, StatusCode};
        use http_body_util::BodyExt;
        use serde_json::{Map, Value};
        use std::sync::Arc;

        struct NoopPagesStore;
        impl ApiStoragePort for NoopPagesStore {
            fn query(
                &self,
                _operation: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }

            fn command(
                &self,
                _operation: &str,
                _payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }
        }

        let root = tempfile::tempdir().unwrap();
        let vite_dir = root.path().join("static/vite");
        let assets_dir = vite_dir.join("assets");
        std::fs::create_dir_all(&assets_dir).unwrap();
        std::fs::write(
            root.path().join("index.html"),
            "<!doctype html><html><head><!-- TOFU_APP_ASSETS --></head><body></body></html>",
        )
        .unwrap();

        // Primary manifest references a worktree-built hash that is missing on disk.
        let primary_manifest = json!({
            "frontend/src/main.ts": {
                "file": "assets/main-UNBUILT1.js",
                "isEntry": true,
            },
        });
        std::fs::write(vite_dir.join("manifest.json"), primary_manifest.to_string()).unwrap();

        let routes =
            NativeRoutes::with_store(Arc::new(NoopPagesStore)).with_project_root(root.path());

        // (a) Without a valid fallback manifest, both shell health and GET / fail closed with 503.
        assert!(application_shell_health(root.path()).is_err());
        assert!(render_index_html_sync(root.path(), "en", "proof").is_err());
        let resp_503 = handle(&routes, &Method::GET, "/", &HeaderMap::new(), "req-503")
            .await
            .expect("index response");
        assert_eq!(resp_503.status(), StatusCode::SERVICE_UNAVAILABLE);

        // (b) A previous-manifest.json whose imported chunk is missing must also fail closed (503).
        let previous_manifest = json!({
            "frontend/src/main.ts": {
                "file": "assets/main-PREV0001.js",
                "css": ["assets/main-PREV0001.css"],
                "imports": ["_shared.js"],
                "isEntry": true,
            },
            "_shared.js": {
                "file": "assets/shared-PREV0001.js",
            },
        });
        std::fs::write(
            vite_dir.join("previous-manifest.json"),
            previous_manifest.to_string(),
        )
        .unwrap();
        std::fs::write(assets_dir.join("main-PREV0001.js"), "export {};").unwrap();
        std::fs::write(assets_dir.join("main-PREV0001.css"), "body{}").unwrap();
        // `shared-PREV0001.js` is not written yet -> fallback must be rejected!
        assert!(application_shell_health(root.path()).is_err());
        let resp_partial = handle(&routes, &Method::GET, "/", &HeaderMap::new(), "req-partial")
            .await
            .expect("index response");
        assert_eq!(resp_partial.status(), StatusCode::SERVICE_UNAVAILABLE);

        // (c) Once all assets referenced by previous-manifest.json exist on disk,
        // shell health succeeds and GET / returns 200 serving the valid fallback bundle.
        std::fs::write(assets_dir.join("shared-PREV0001.js"), "export {};").unwrap();
        assert!(application_shell_health(root.path()).is_ok());
        let resp_200 = handle(&routes, &Method::GET, "/", &HeaderMap::new(), "req-200")
            .await
            .expect("index response");
        assert_eq!(resp_200.status(), StatusCode::OK);
        let body = resp_200.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8_lossy(&body);
        assert!(html.contains("src=\"static/vite/assets/main-PREV0001.js\""));
        assert!(html.contains("href=\"static/vite/assets/main-PREV0001.css\""));
        assert!(html.contains("href=\"static/vite/assets/shared-PREV0001.js\""));
        assert!(!html.contains("main-UNBUILT1.js"));

        // (d) Once the primary manifest's asset appears, primary immediately wins again.
        std::fs::write(assets_dir.join("main-UNBUILT1.js"), "export {};").unwrap();
        let html_primary = render_index_html_sync(root.path(), "en", "proof").unwrap();
        assert!(html_primary.contains("src=\"static/vite/assets/main-UNBUILT1.js\""));

        // (e) Shell template cache invalidates immediately when an injected fragment changes,
        // and GET / negotiates gzip compression when Accept-Encoding: gzip is sent.
        let panels_dir = root.path().join("static/settings_panels");
        std::fs::create_dir_all(&panels_dir).unwrap();
        std::fs::write(
            root.path().join("index.html"),
            "<!doctype html><html><head><!-- TOFU_APP_ASSETS --></head><body><!-- SETTINGS_PANEL:demo --></body></html>",
        )
        .unwrap();
        std::fs::write(
            panels_dir.join("demo.html"),
            "<section>v1-panel-content</section>",
        )
        .unwrap();
        let v1 = render_index_html_sync(root.path(), "zh", "proof-1").unwrap();
        assert!(v1.contains("v1-panel-content"));

        // Rewrite fragment with different length -> exact stamp invalidation refreshes immediately.
        std::fs::write(
            panels_dir.join("demo.html"),
            "<section>v2-updated-panel-content-longer-for-gzip-compression-test-payload-repeated-repeated-repeated</section>",
        )
        .unwrap();
        let v2 = render_index_html_sync(root.path(), "zh", "proof-2").unwrap();
        assert!(v2.contains("v2-updated-panel-content"));

        let mut gz_headers = HeaderMap::new();
        gz_headers.insert(
            http::header::ACCEPT_ENCODING,
            http::HeaderValue::from_static("gzip, deflate"),
        );
        let gz_resp = handle(&routes, &Method::GET, "/", &gz_headers, "req-gz")
            .await
            .expect("gzipped index response");
        assert_eq!(gz_resp.status(), StatusCode::OK);
        assert_eq!(
            gz_resp
                .headers()
                .get(http::header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip")
        );
        let gz_bytes = gz_resp.into_body().collect().await.unwrap().to_bytes();
        let mut decoder = flate2::read::GzDecoder::new(&gz_bytes[..]);
        let mut decoded = String::new();
        std::io::Read::read_to_string(&mut decoder, &mut decoded).unwrap();
        assert!(decoded.contains("v2-updated-panel-content"));
    }

    #[test]
    fn render_index_html_preloads_hashed_vite_i18n_catalog_never_raw_frontend_src_path() {
        let root = tempfile::tempdir().expect("tempdir");
        let vite_dir = root.path().join("static/vite");
        let assets_dir = vite_dir.join("assets");
        let raw_i18n_dir = root.path().join("frontend/src/i18n/generated");
        std::fs::create_dir_all(&assets_dir).unwrap();
        std::fs::create_dir_all(&raw_i18n_dir).unwrap();
        std::fs::write(
            root.path().join("index.html"),
            "<!doctype html><html><head><!-- TOFU_APP_ASSETS --></head><body></body></html>",
        )
        .unwrap();
        std::fs::write(raw_i18n_dir.join("zh.generated.json"), "{}").unwrap();
        std::fs::write(assets_dir.join("main-TEST01.js"), "export {};").unwrap();
        std::fs::write(assets_dir.join("zh.generated-HASH01.json"), "{}").unwrap();
        std::fs::write(
            vite_dir.join("manifest.json"),
            r#"{
                "frontend/src/main.ts": {"file": "assets/main-TEST01.js", "isEntry": true},
                "frontend/src/i18n/generated/zh.generated.json": {"file": "assets/zh.generated-HASH01.json"}
            }"#,
        )
        .unwrap();

        let html = super::render_index_html_sync(root.path(), "zh", "proof").expect("render index");
        assert!(
            html.contains(
                r#"<link rel="preload" as="fetch" crossorigin href="static/vite/assets/zh.generated-HASH01.json">"#
            ),
            "expected hashed Vite i18n preload, got: {html}"
        );
        assert!(
            !html.contains("/frontend/src/i18n/generated/"),
            "raw unserved frontend/src path must never be emitted: {html}"
        );
    }

    #[tokio::test]
    async fn pages_reads_and_hashed_css_reject_symlink_fifo_oversize_and_clobber() {
        use crate::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
        use http::{HeaderMap, Method, StatusCode};
        use serde_json::{Map, Value};
        use std::collections::HashMap;
        use std::sync::Arc;

        struct NoopStore;
        impl ApiStoragePort for NoopStore {
            fn query(
                &self,
                _op: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }
            fn command(
                &self,
                _op: &str,
                _payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let limit = crate::MAX_NATIVE_JSON_BODY_BYTES;
        let padded = |prefix: &str, suffix: &str| {
            format!(
                "{prefix}{}{suffix}",
                " ".repeat(limit + 1 - prefix.len() - suffix.len())
            )
        };

        // 1. resolve_ui_lang (languages.json)
        let ok_lang_root = tmp.path().join("lang_ok");
        std::fs::create_dir_all(ok_lang_root.join("frontend/src/i18n")).unwrap();
        let ok_lang_file = ok_lang_root.join("frontend/src/i18n/languages.json");
        std::fs::write(
            &ok_lang_file,
            r#"{"default":"fr","languages":[{"code":"fr"}]}"#,
        )
        .unwrap();
        assert_eq!(super::resolve_ui_lang(&ok_lang_root, &HashMap::new()), "fr");

        let big_lang_root = tmp.path().join("lang_big");
        std::fs::create_dir_all(big_lang_root.join("frontend/src/i18n")).unwrap();
        std::fs::write(
            big_lang_root.join("frontend/src/i18n/languages.json"),
            padded(r#"{"default":"fr","languages":[{"code":"fr"}]"#, "}"),
        )
        .unwrap();
        assert_eq!(
            super::resolve_ui_lang(&big_lang_root, &HashMap::new()),
            "zh"
        );

        // 2. resolve_vite_entry_key (authoring-inputs.json)
        let ok_auth_root = tmp.path().join("auth_ok");
        std::fs::create_dir_all(ok_auth_root.join("frontend")).unwrap();
        let ok_auth_file = ok_auth_root.join("frontend/authoring-inputs.json");
        std::fs::write(&ok_auth_file, r#"{"entries":{"main":"custom/main.ts"}}"#).unwrap();
        assert_eq!(
            super::resolve_vite_entry_key(&ok_auth_root, "main"),
            "custom/main.ts"
        );

        let big_auth_root = tmp.path().join("auth_big");
        std::fs::create_dir_all(big_auth_root.join("frontend")).unwrap();
        std::fs::write(
            big_auth_root.join("frontend/authoring-inputs.json"),
            padded(r#"{"entries":{"main":"custom/main.ts"}"#, "}"),
        )
        .unwrap();
        assert_eq!(
            super::resolve_vite_entry_key(&big_auth_root, "main"),
            "frontend/src/main.ts"
        );

        // 3. load_parsed_manifest
        let ok_manifest = outside.join("manifest.json");
        std::fs::write(&ok_manifest, r#"{"a":1}"#).unwrap();
        assert!(super::load_parsed_manifest(&ok_manifest).is_ok());
        let big_manifest = tmp.path().join("big_manifest.json");
        std::fs::write(&big_manifest, padded(r#"{"a":1"#, "}")).unwrap();
        assert!(super::load_parsed_manifest(&big_manifest).is_err());

        // 4. css_link_tag read oversize & hashed_path no-clobber
        let big_css_root = tmp.path().join("css_big");
        std::fs::create_dir_all(big_css_root.join("static")).unwrap();
        std::fs::write(
            big_css_root.join("static/styles.css"),
            "a".repeat(limit + 1),
        )
        .unwrap();
        assert_eq!(
            super::css_link_tag(&big_css_root, "styles"),
            r#"<link rel="stylesheet" href="static/styles.css">"#
        );

        let css_bytes = b"body{color:green}";
        let hash = &super::sha256_hex(css_bytes)[..8];
        let hashed_name = format!("styles-{hash}.css");
        let existing_css_root = tmp.path().join("css_existing");
        std::fs::create_dir_all(existing_css_root.join("static")).unwrap();
        std::fs::write(existing_css_root.join("static/styles.css"), css_bytes).unwrap();
        let existing_hashed = existing_css_root.join("static").join(&hashed_name);
        std::fs::write(&existing_hashed, b"keep-existing").unwrap();
        let _ = super::css_link_tag(&existing_css_root, "styles");
        assert_eq!(std::fs::read(&existing_hashed).unwrap(), b"keep-existing");

        // 5. inject_named_markers_tracked, load_assembled_index_template, application_shell_health, load_admin_template
        let frag_dir = tmp.path().join("frags");
        std::fs::create_dir_all(&frag_dir).unwrap();
        let ok_frag = outside.join("ok_frag.html");
        std::fs::write(&ok_frag, "<p>hi</p>").unwrap();
        std::fs::write(frag_dir.join("big.html"), "x".repeat(limit + 1)).unwrap();
        let mut tracked = Vec::new();
        let rendered_big_frag = super::inject_named_markers_tracked(
            "<!-- P:big -->".to_owned(),
            "P:",
            &frag_dir,
            &mut tracked,
        );
        assert_eq!(rendered_big_frag, "<!-- P:big -->");

        let big_idx_root = tmp.path().join("idx_big");
        std::fs::create_dir_all(big_idx_root.join("static")).unwrap();
        std::fs::write(
            big_idx_root.join("index.html"),
            padded("<!doctype html><!-- TOFU_APP_ASSETS -->", ""),
        )
        .unwrap();
        assert!(super::load_assembled_index_template(&big_idx_root).is_err());
        assert!(super::application_shell_health(&big_idx_root).is_err());

        let big_raw_root = tmp.path().join("raw_big");
        std::fs::create_dir_all(big_raw_root.join("static")).unwrap();
        std::fs::write(
            big_raw_root.join("index.html"),
            padded("<!doctype html>", ""),
        )
        .unwrap();
        let routes_raw_big =
            NativeRoutes::with_store(Arc::new(NoopStore)).with_project_root(&big_raw_root);
        let resp_raw_big = super::handle(
            &routes_raw_big,
            &Method::GET,
            "/",
            &HeaderMap::new(),
            "req-raw-big",
        )
        .await
        .unwrap();
        assert_eq!(resp_raw_big.status(), StatusCode::SERVICE_UNAVAILABLE);

        let big_admin_root = tmp.path().join("admin_big");
        std::fs::create_dir_all(big_admin_root.join("static")).unwrap();
        std::fs::write(
            big_admin_root.join("static/admin.html"),
            padded("<!-- TOFU_ADMIN_ASSETS -->", ""),
        )
        .unwrap();
        assert!(super::load_admin_template(&big_admin_root).is_err());

        #[cfg(unix)]
        {
            // Symlinks rejected for all page reads.
            let link_lang_root = tmp.path().join("lang_link");
            std::fs::create_dir_all(link_lang_root.join("frontend/src/i18n")).unwrap();
            std::os::unix::fs::symlink(
                &ok_lang_file,
                link_lang_root.join("frontend/src/i18n/languages.json"),
            )
            .unwrap();
            assert_eq!(
                super::resolve_ui_lang(&link_lang_root, &HashMap::new()),
                "zh"
            );

            let link_auth_root = tmp.path().join("auth_link");
            std::fs::create_dir_all(link_auth_root.join("frontend")).unwrap();
            std::os::unix::fs::symlink(
                &ok_auth_file,
                link_auth_root.join("frontend/authoring-inputs.json"),
            )
            .unwrap();
            assert_eq!(
                super::resolve_vite_entry_key(&link_auth_root, "main"),
                "frontend/src/main.ts"
            );

            let link_manifest = tmp.path().join("link_manifest.json");
            std::os::unix::fs::symlink(&ok_manifest, &link_manifest).unwrap();
            assert!(super::load_parsed_manifest(&link_manifest).is_err());

            let link_css_src = outside.join("src.css");
            std::fs::write(&link_css_src, css_bytes).unwrap();
            let link_css_root = tmp.path().join("css_link");
            std::fs::create_dir_all(link_css_root.join("static")).unwrap();
            std::os::unix::fs::symlink(&link_css_src, link_css_root.join("static/styles.css"))
                .unwrap();
            assert_eq!(
                super::css_link_tag(&link_css_root, "styles"),
                r#"<link rel="stylesheet" href="static/styles.css">"#
            );

            // hashed_path live symlink, dangling symlink, and FIFO must never be clobbered or block.
            let victim = outside.join("css_victim.css");
            std::fs::write(&victim, b"keep-victim").unwrap();
            let live_hash_root = tmp.path().join("css_live_hash");
            std::fs::create_dir_all(live_hash_root.join("static")).unwrap();
            std::fs::write(live_hash_root.join("static/styles.css"), css_bytes).unwrap();
            std::os::unix::fs::symlink(&victim, live_hash_root.join("static").join(&hashed_name))
                .unwrap();
            let _ = super::css_link_tag(&live_hash_root, "styles");
            assert_eq!(std::fs::read(&victim).unwrap(), b"keep-victim");

            let dangling_target = outside.join("css_dangling_target.css");
            let dangling_hash_root = tmp.path().join("css_dangling_hash");
            std::fs::create_dir_all(dangling_hash_root.join("static")).unwrap();
            std::fs::write(dangling_hash_root.join("static/styles.css"), css_bytes).unwrap();
            std::os::unix::fs::symlink(
                &dangling_target,
                dangling_hash_root.join("static").join(&hashed_name),
            )
            .unwrap();
            let _ = super::css_link_tag(&dangling_hash_root, "styles");
            assert!(!dangling_target.exists());

            let fifo_hash_root = tmp.path().join("css_fifo_hash");
            std::fs::create_dir_all(fifo_hash_root.join("static")).unwrap();
            std::fs::write(fifo_hash_root.join("static/styles.css"), css_bytes).unwrap();
            let fifo_hashed = fifo_hash_root.join("static").join(&hashed_name);
            crate::test_fs_helpers::make_fifo(&fifo_hashed);
            let root_for_t = fifo_hash_root.clone();
            let _ = crate::test_fs_helpers::run_sync_no_fifo_block(
                &fifo_hashed,
                true,
                "css_link_tag hashed FIFO",
                move || super::css_link_tag(&root_for_t, "styles"),
            );

            std::os::unix::fs::symlink(&ok_frag, frag_dir.join("link.html")).unwrap();
            let mut tracked = Vec::new();
            assert_eq!(
                super::inject_named_markers_tracked(
                    "<!-- P:link -->".to_owned(),
                    "P:",
                    &frag_dir,
                    &mut tracked,
                ),
                "<!-- P:link -->"
            );

            let real_idx = outside.join("index.html");
            std::fs::write(&real_idx, "<!-- TOFU_APP_ASSETS -->").unwrap();
            let link_idx_root = tmp.path().join("idx_link");
            std::fs::create_dir_all(link_idx_root.join("static")).unwrap();
            std::os::unix::fs::symlink(&real_idx, link_idx_root.join("index.html")).unwrap();
            assert!(super::load_assembled_index_template(&link_idx_root).is_err());
            assert!(super::application_shell_health(&link_idx_root).is_err());

            let real_raw_idx = outside.join("raw_index.html");
            std::fs::write(&real_raw_idx, "<!doctype html><p>raw</p>").unwrap();
            let link_raw_root = tmp.path().join("raw_link");
            std::fs::create_dir_all(link_raw_root.join("static")).unwrap();
            std::os::unix::fs::symlink(&real_raw_idx, link_raw_root.join("index.html")).unwrap();
            let routes_raw_link =
                NativeRoutes::with_store(Arc::new(NoopStore)).with_project_root(&link_raw_root);
            let resp_raw_link = super::handle(
                &routes_raw_link,
                &Method::GET,
                "/",
                &HeaderMap::new(),
                "req-raw-link",
            )
            .await
            .unwrap();
            assert_eq!(resp_raw_link.status(), StatusCode::SERVICE_UNAVAILABLE);

            let real_admin = outside.join("admin.html");
            std::fs::write(&real_admin, "<!-- TOFU_ADMIN_ASSETS -->").unwrap();
            let link_admin_root = tmp.path().join("admin_link");
            std::fs::create_dir_all(link_admin_root.join("static")).unwrap();
            std::os::unix::fs::symlink(&real_admin, link_admin_root.join("static/admin.html"))
                .unwrap();
            assert!(super::load_admin_template(&link_admin_root).is_err());

            // Non-blocking FIFO check on async raw index fallback and sync manifest read.
            let fifo_manifest = tmp.path().join("fifo_manifest.json");
            crate::test_fs_helpers::make_fifo(&fifo_manifest);
            let fm = fifo_manifest.clone();
            let err = crate::test_fs_helpers::run_sync_no_fifo_block(
                &fifo_manifest,
                false,
                "load_parsed_manifest FIFO",
                move || super::load_parsed_manifest(&fm).is_err(),
            );
            assert!(err);

            let fifo_raw_root = tmp.path().join("raw_fifo");
            std::fs::create_dir_all(fifo_raw_root.join("static")).unwrap();
            let fifo_idx = fifo_raw_root.join("index.html");
            crate::test_fs_helpers::make_fifo(&fifo_idx);
            let routes_fifo =
                NativeRoutes::with_store(Arc::new(NoopStore)).with_project_root(&fifo_raw_root);
            let resp_fifo = crate::test_fs_helpers::run_async_no_fifo_block(
                &fifo_idx,
                false,
                "pages handle raw index FIFO",
                super::handle(
                    &routes_fifo,
                    &Method::GET,
                    "/",
                    &HeaderMap::new(),
                    "req-raw-fifo",
                ),
            )
            .await
            .unwrap();
            assert_eq!(resp_fifo.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
    }
}
