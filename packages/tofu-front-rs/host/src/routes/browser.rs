//! Authenticated extension poll, live browser status, grants and installation
//! routes. The composed bridge port owns transient devices and commands.

mod extension_package;
pub(crate) mod ws;
pub(super) use extension_package::download_extension;

use crate::auth::AuthContext;
use crate::auth_mode::is_loopback_ip;
use crate::routes::database_panel::{read_regular_nofollow_to_string_bounded, BoundedReadError};
use crate::routes::{
    now_seconds, parse_json_body, query_param, raw_json_response_with_headers, require_owner_id,
    site_packs, update_json_file_atomic, v4_bad_request, v4_conditional_read_response,
    v4_forbidden, v4_internal_error, v4_json_response, v4_not_found, v4_unauthorized,
    JsonFileError, NativeRoutes,
};
use crate::storage_auth::ProtectedHosts;
use crate::BoxBody;
use http::header::{HeaderName, HeaderValue};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use tofu_browser::protocol::PROTOCOL_VERSION;
const PROBE_CACHE_TTL: Duration = Duration::from_secs(60);

#[derive(Default, Clone)]
struct OwnerBrowserTelemetry {
    total_commands: u64,
    incompatible_clients: HashMap<String, Value>,
    locked_out_clients: HashMap<String, Value>,
    last_fallback: Option<Value>,
}

fn browser_telemetry() -> &'static Mutex<HashMap<u64, OwnerBrowserTelemetry>> {
    static STATE: OnceLock<Mutex<HashMap<u64, OwnerBrowserTelemetry>>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn record_browser_command(owner: u64, count: u64) {
    if count == 0 {
        return;
    }
    if let Ok(mut map) = browser_telemetry().lock() {
        let entry = map.entry(owner).or_default();
        entry.total_commands = entry.total_commands.saturating_add(count);
    }
}

pub(crate) fn record_browser_fallback(owner: u64, host: &str, ok: bool, detail: &str) {
    if let Ok(mut map) = browser_telemetry().lock() {
        let entry = map.entry(owner).or_default();
        entry.last_fallback = Some(json!({
            "host": host,
            "ok": ok,
            "detail": detail,
            "at": now_seconds(),
        }));
    }
}

fn record_locked_out_client(owner: u64, client_id: &str, reason: &str) {
    if client_id.is_empty() {
        return;
    }
    if let Ok(mut map) = browser_telemetry().lock() {
        let entry = map.entry(owner).or_default();
        entry.locked_out_clients.insert(
            client_id.to_owned(),
            json!({
                "client_id": client_id,
                "reason": reason,
                "lastSeen": now_seconds(),
            }),
        );
    }
}

fn record_incompatible_client(owner: u64, body: &Map<String, Value>) {
    let client_id = body
        .get("clientId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if client_id.is_empty() {
        return;
    }
    let profile = body
        .get("profile")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let protocol_version = body
        .get("protocolVersion")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let ext_version = body
        .get("extVersion")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if let Ok(mut map) = browser_telemetry().lock() {
        let entry = map.entry(owner).or_default();
        entry.incompatible_clients.insert(
            client_id.to_owned(),
            json!({
                "client_id": client_id,
                "profile": profile,
                "protocolVersion": protocol_version,
                "requiredProtocolVersion": PROTOCOL_VERSION,
                "extVersion": ext_version,
                "lastSeen": now_seconds(),
            }),
        );
    }
}

fn record_poll_success(owner: u64, client_id: &str, dispatched_commands: u64) {
    if let Ok(mut map) = browser_telemetry().lock() {
        let entry = map.entry(owner).or_default();
        if !client_id.is_empty() {
            entry.incompatible_clients.remove(client_id);
            entry.locked_out_clients.remove(client_id);
        }
        entry.total_commands = entry.total_commands.saturating_add(dispatched_commands);
    }
}

#[derive(Clone)]
struct LocalBrowserInfo {
    family: &'static str,
    name: &'static str,
    extensions_url: &'static str,
    binary: String,
}

fn detect_local_browser_uncached() -> Option<LocalBrowserInfo> {
    const FAMILIES: &[(&str, &str, &str, &[&str])] = &[
        (
            "chrome",
            "Chrome",
            "chrome://extensions",
            &["google-chrome", "google-chrome-stable", "chrome"],
        ),
        (
            "edge",
            "Edge",
            "edge://extensions",
            &["microsoft-edge", "microsoft-edge-stable", "msedge"],
        ),
        (
            "chromium",
            "Chromium",
            "chrome://extensions",
            &["chromium", "chromium-browser"],
        ),
    ];
    let path_var = std::env::var_os("PATH")?;
    let dirs: Vec<PathBuf> = std::env::split_paths(&path_var).collect();
    for &(family, name, extensions_url, posix_names) in FAMILIES {
        for bin in posix_names {
            for dir in &dirs {
                let candidate = dir.join(bin);
                if is_executable_file(&candidate) {
                    return Some(LocalBrowserInfo {
                        family,
                        name,
                        extensions_url,
                        binary: candidate.to_string_lossy().into_owned(),
                    });
                }
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    tofu_bytes_util::is_executable_file(path)
}

type BrowserProbeCache = Mutex<Option<(Instant, Option<LocalBrowserInfo>)>>;

fn detect_local_browser_cached() -> Option<LocalBrowserInfo> {
    static CACHE: OnceLock<BrowserProbeCache> = OnceLock::new();
    let lock = CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if let Some((at, ref cached)) = *guard {
        if now.duration_since(at) < PROBE_CACHE_TTL {
            return cached.clone();
        }
    }
    let probed = detect_local_browser_uncached();
    *guard = Some((now, probed.clone()));
    probed
}

type ExtVersionStamp = Option<(SystemTime, u64)>;
type ExtVersionCache = Mutex<HashMap<PathBuf, (ExtVersionStamp, String)>>;

fn served_ext_version_cached(repo_root: &Path) -> String {
    static CACHE: OnceLock<ExtVersionCache> = OnceLock::new();
    let manifest_path = repo_root.join("browser_extension").join("manifest.json");
    let stamp = std::fs::symlink_metadata(&manifest_path)
        .ok()
        .filter(|meta| meta.file_type().is_file())
        .and_then(|meta| Some((meta.modified().ok()?, meta.len())));
    let lock = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = lock.lock() {
        if let Some((cached_stamp, cached_ver)) = guard.get(&manifest_path) {
            if *cached_stamp == stamp {
                return cached_ver.clone();
            }
        }
    }
    let ver =
        read_regular_nofollow_to_string_bounded(&manifest_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.get("version").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_default();
    if let Ok(mut guard) = lock.lock() {
        guard.insert(manifest_path, (stamp, ver.clone()));
    }
    ver
}

/// Emit a documented browser extension / bridge domain JSON response via the
/// shared envelope helper with `x-request-id` preserved.
fn browser_domain_json_response(
    method: &Method,
    status: StatusCode,
    payload: &Value,
    request_id: &str,
) -> Response<BoxBody> {
    let mut extra = Vec::with_capacity(1);
    if let Ok(val) = HeaderValue::from_str(request_id) {
        extra.push((HeaderName::from_static("x-request-id"), val));
    }
    raw_json_response_with_headers(method, status, payload, Some("no-store"), &extra)
}

use tofu_browser::bridge::PollError;

const FORWARDED_OR_TUNNEL_HEADERS: &[&str] = &[
    "forwarded",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "x-real-ip",
    "cf-connecting-ip",
    "cf-ray",
    "true-client-ip",
    "fly-client-ip",
    "x-vercel-forwarded-for",
];

fn request_is_forwarded_or_tunneled(routes: &NativeRoutes, headers: &HeaderMap) -> bool {
    if FORWARDED_OR_TUNNEL_HEADERS
        .iter()
        .any(|name| headers.contains_key(*name))
    {
        return true;
    }
    let host = headers
        .get(http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if let Some(supervisor) = routes.remote_access_supervisor() {
        if supervisor
            .protected_hosts()
            .request_is_tunneled(headers, host)
        {
            return true;
        }
    }
    ProtectedHosts::default().request_is_tunneled(headers, host)
}

const POLL_PATH: &str = "/api/browser/poll";
const ACCESS_PATH: &str = "/api/v4/browser/access";
const EXACT_FIELDS: &[&str] = &[
    "grant",
    "readDeniedDomains",
    "read_denied_domains",
    "revoke",
    "writeGrants",
    "write_grants",
];

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    (*method == Method::PUT && path == ACCESS_PATH)
        || (*method == Method::POST
            && matches!(path, "/api/v4/browser/open-extensions" | POLL_PATH))
}

fn store_path(routes: &NativeRoutes) -> PathBuf {
    routes.config_dir().join("browser_access.json")
}

/// Mirror `packages/tofu-browser/src`.
pub(crate) fn normalize_domain(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return String::new();
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed
    } else {
        format!("https://{trimmed}")
    };
    let Ok(parsed) = url::Url::parse(&with_scheme) else {
        return String::new();
    };
    let Some(host_str) = parsed.host_str() else {
        return String::new();
    };
    let host = host_str.to_ascii_lowercase();
    let host = host.trim_end_matches('.');
    let host = host.strip_prefix("www.").unwrap_or(host);
    host.to_owned()
}

fn value_to_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_owned()
            } else {
                "False".to_owned()
            }
        }
        _ => String::new(),
    }
}

fn value_to_f64(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn owner_policy_key(owner_id: i64, tenant_id: Option<&str>) -> String {
    let user_id = owner_id.to_string();
    tofu_browser::access::scoped_user_key(tenant_id, &user_id).unwrap_or(user_id)
}

fn read_policy_from_doc(doc: &Value, owner_id: i64, tenant_id: Option<&str>) -> Value {
    let user_id = owner_id.to_string();
    let policy_key = owner_policy_key(owner_id, tenant_id);
    let row = doc
        .as_object()
        .and_then(|o| o.get("users"))
        .and_then(Value::as_object)
        .and_then(|users| users.get(&policy_key))
        .and_then(Value::as_object);

    let mut denies = BTreeSet::new();
    if let Some(arr) = row
        .and_then(|r| r.get("read_denied_domains"))
        .and_then(Value::as_array)
    {
        for item in arr {
            let norm = normalize_domain(&value_to_string(Some(item)));
            if !norm.is_empty() {
                denies.insert(norm);
            }
        }
    }

    let mut grants = Vec::new();
    if let Some(arr) = row
        .and_then(|r| r.get("write_grants"))
        .and_then(Value::as_array)
    {
        for grant in arr {
            let Some(g) = grant.as_object() else {
                continue;
            };
            let domain = normalize_domain(&value_to_string(g.get("domain")));
            if domain.is_empty() {
                continue;
            }
            let client_id = value_to_string(g.get("client_id"));
            let profile = value_to_string(g.get("profile"));
            let granted_by_raw = value_to_string(g.get("granted_by"));
            let granted_by = if granted_by_raw.is_empty() {
                user_id.to_owned()
            } else {
                granted_by_raw
            };
            grants.push(json!({
                "domain": domain,
                "client_id": client_id,
                "profile": profile,
                "granted_by": granted_by,
                "granted_at": value_to_f64(g.get("granted_at")),
                "last_used_at": value_to_f64(g.get("last_used_at")),
            }));
        }
    }

    json!({
        "read_denied_domains": denies.into_iter().collect::<Vec<_>>(),
        "write_grants": grants,
    })
}

async fn load_doc_async(path: &Path) -> Result<Value, String> {
    let path = path.to_path_buf();
    let read_res = crate::spawn_blocking(move || {
        read_regular_nofollow_to_string_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES)
    })
    .await
    .map_err(|_| "Failed to read browser access policy".to_owned())?;
    match read_res {
        Ok(text) => {
            let parsed: Value = serde_json::from_str(&text)
                .map_err(|_| "Browser access policy file is corrupt".to_owned())?;
            if !parsed.is_object() {
                return Err("Browser access policy file is not a JSON object".to_owned());
            }
            Ok(parsed)
        }
        Err(BoundedReadError::NotFound) => Ok(json!({})),
        Err(BoundedReadError::TooLarge { .. }) => {
            Err("Browser access policy file exceeds maximum size".to_owned())
        }
        Err(BoundedReadError::Symlink) => {
            Err("Browser access policy file must not be a symlink".to_owned())
        }
        Err(BoundedReadError::NotRegularFile) => {
            Err("Browser access policy file must be a regular file".to_owned())
        }
        Err(BoundedReadError::Io(err)) => {
            Err(format!("Failed to read browser access policy: {err}"))
        }
    }
}

pub(crate) async fn bridge_status(routes: &NativeRoutes, owner: i64) -> Result<Value, PollError> {
    let Some(bridge) = routes.browser_bridge.clone() else {
        return Ok(json!({"clients":[],"pendingCommands":0}));
    };
    let owner = u64::try_from(owner).map_err(|_| PollError::Unavailable)?;
    crate::spawn_blocking(move || bridge.status(owner))
        .await
        .unwrap_or(Err(PollError::Unavailable))
}

/// Read-only bridge status: a missing resident bridge is an empty client set,
/// never a missing route. Mutations still surface `PollError::Unavailable`.
async fn bridge_status_for_read(routes: &NativeRoutes, owner: i64) -> Result<Value, PollError> {
    match bridge_status(routes, owner).await {
        Ok(status) => Ok(status),
        Err(PollError::Unavailable) => Ok(json!({
            "clients": [],
            "pendingCommands": 0,
            "bridge": "unavailable",
        })),
        Err(error) => Err(error),
    }
}

fn bridge_error(method: &Method, error: PollError, request_id: &str) -> Response<BoxBody> {
    let (status, detail) = match error {
        PollError::Upgrade => (
            StatusCode::UPGRADE_REQUIRED,
            "Upgrade the browser extension.",
        ),
        PollError::Invalid => (StatusCode::BAD_REQUEST, "Invalid browser extension poll."),
        PollError::Oversized => (
            StatusCode::PAYLOAD_TOO_LARGE,
            "Browser poll exceeds the private frame limit.",
        ),
        PollError::Unavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            "The browser bridge owner is unavailable.",
        ),
    };
    browser_domain_json_response(
        method,
        status,
        &json!({
            "ok":false, "error":error.code(), "detail":detail, "request_id":request_id,
            "requiredProtocolVersion":PROTOCOL_VERSION
        }),
        request_id,
    )
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    peer_ip: Option<IpAddr>,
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
    peer_ip: Option<IpAddr>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if *method == Method::POST && path == POLL_PATH {
        let Some(owner) = require_owner_id(principal).and_then(|id| u64::try_from(id).ok()) else {
            return Some(browser_domain_json_response(
                method,
                StatusCode::UNAUTHORIZED,
                &json!({"ok":false,"error":"bridge_auth_required"}),
                request_id,
            ));
        };
        if !principal.is_some_and(|principal| principal.scopes.contains("agents:bridge")) {
            if let Ok(parsed) = parse_json_body(body, headers, true, false, None) {
                if let Some(cid) = parsed
                    .get("clientId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    record_locked_out_client(owner, cid, "bridge_auth_required");
                }
            }
            return Some(browser_domain_json_response(
                method,
                StatusCode::UNAUTHORIZED,
                &json!({"ok":false,"error":"bridge_auth_required"}),
                request_id,
            ));
        }
        let Some(bridge) = routes.browser_bridge().cloned() else {
            return Some(bridge_error(method, PollError::Unavailable, request_id));
        };
        let Ok(body) = parse_json_body(body, headers, true, false, None) else {
            return Some(bridge_error(method, PollError::Invalid, request_id));
        };
        let poll_body_for_telemetry = body.clone();
        let response = crate::spawn_blocking(move || bridge.poll(owner, &Value::Object(body)))
            .await
            .unwrap_or(Err(PollError::Unavailable));
        return Some(match response {
            Ok(value) => {
                let cid = value
                    .get("client_id")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        poll_body_for_telemetry
                            .get("clientId")
                            .and_then(Value::as_str)
                    })
                    .unwrap_or("");
                let dispatched = value
                    .get("commands")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len) as u64;
                record_poll_success(owner, cid, dispatched);
                browser_domain_json_response(method, StatusCode::OK, &value, request_id)
            }
            Err(error) => {
                if error == PollError::Upgrade {
                    record_incompatible_client(owner, &poll_body_for_telemetry);
                }
                bridge_error(method, error, request_id)
            }
        });
    }
    if path == "/api/v4/browser/open-extensions" {
        if *method != Method::POST {
            return None;
        }
        if require_owner_id(principal).is_none() {
            return Some(v4_unauthorized(method, path, request_id));
        }
        if !principal.is_some_and(|ctx| ctx.has_scope("admin")) {
            return Some(v4_forbidden(
                method,
                "Admin scope required",
                path,
                request_id,
            ));
        }
        let is_local = peer_ip.is_none_or(is_loopback_ip)
            && !request_is_forwarded_or_tunneled(routes, headers);
        if !is_local {
            return Some(v4_forbidden(
                method,
                "The extensions page can only be opened when you are browsing from the same machine the server runs on.",
                path,
                request_id,
            ));
        }
        let browser = crate::spawn_blocking(detect_local_browser_cached)
            .await
            .ok()
            .flatten();
        let Some(info) = browser else {
            return Some(v4_not_found(
                method,
                "No Chromium-family browser was found on this machine — open the extensions page manually instead.",
                path,
                request_id,
            ));
        };
        let bin = info.binary.clone();
        let url = info.extensions_url;
        let spawn_res = crate::spawn_blocking(move || {
            std::process::Command::new(&bin)
                .arg(url)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map(|_| ())
        })
        .await;
        return match spawn_res {
            Ok(Ok(())) => Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "opened": info.extensions_url,
                    "browser": info.binary,
                    "browserName": info.name,
                }),
                request_id,
            )),
            _ => Some(v4_internal_error(
                method,
                "Failed to launch browser",
                path,
                request_id,
            )),
        };
    }
    if path == "/api/v4/browser/status" {
        if !matches!(method, &Method::GET | &Method::HEAD) {
            return None;
        }
        let Some(owner) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let live = match bridge_status_for_read(routes, owner).await {
            Ok(status) => status,
            Err(error) => return Some(bridge_error(method, error, request_id)),
        };
        let clients = live["clients"].as_array().cloned().unwrap_or_default();
        let freshest = clients
            .iter()
            .max_by(|left, right| {
                left["lastPoll"]
                    .as_f64()
                    .unwrap_or(0.0)
                    .total_cmp(&right["lastPoll"].as_f64().unwrap_or(0.0))
            })
            .unwrap_or(&Value::Null);
        let data_dir = routes.data_dir();
        let project_root = routes.project_root();
        let is_loopback = status_peer_is_loopback(peer_ip);
        let Ok((local_browser, served_ext_version, extension_path)) =
            crate::spawn_blocking(move || {
                let repo_root = site_packs::repo_root_from(&data_dir, &project_root);
                let lb = detect_local_browser_cached();
                let ver = served_ext_version_cached(&repo_root);
                let ext_dir = repo_root.join("browser_extension");
                let ext_path = if ext_dir.is_dir() && is_loopback && lb.is_some() {
                    Some(ext_dir.to_string_lossy().into_owned())
                } else {
                    None
                };
                (lb, ver, ext_path)
            })
            .await
        else {
            return Some(v4_internal_error(
                method,
                "Failed to inspect local browser environment",
                path,
                request_id,
            ));
        };
        let local_browser_json = local_browser.map(|lb| {
            json!({
                "family": lb.family,
                "name": lb.name,
                "extensionsUrl": lb.extensions_url,
            })
        });
        let owner_u64 = u64::try_from(owner).ok();
        let telemetry = owner_u64
            .and_then(|uid| {
                browser_telemetry()
                    .lock()
                    .ok()
                    .and_then(|map| map.get(&uid).cloned())
            })
            .unwrap_or_default();
        let pending_commands = live["pendingCommands"].as_u64().unwrap_or(0);
        let total_commands = live
            .get("totalCommands")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| telemetry.total_commands.max(pending_commands));
        let connected_ids: HashSet<&str> = clients
            .iter()
            .filter_map(|c| c.get("client_id").and_then(Value::as_str))
            .collect();
        let mut locked_out_clients: Vec<Value> = live
            .get("lockedOutClients")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut seen_locked: HashSet<String> = locked_out_clients
            .iter()
            .filter_map(|c| {
                c.get("client_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect();
        for (cid, entry) in &telemetry.locked_out_clients {
            if !connected_ids.contains(cid.as_str()) && seen_locked.insert(cid.clone()) {
                locked_out_clients.push(entry.clone());
            }
        }
        let mut incompatible_clients: Vec<Value> = live
            .get("incompatibleClients")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut seen_incompat: HashSet<String> = incompatible_clients
            .iter()
            .filter_map(|c| {
                c.get("client_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect();
        for client in &clients {
            let proto = client
                .get("protocolVersion")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if proto < PROTOCOL_VERSION {
                if let Some(cid) = client.get("client_id").and_then(Value::as_str) {
                    if seen_incompat.insert(cid.to_owned()) {
                        incompatible_clients.push(json!({
                            "client_id": cid,
                            "profile": client.get("profile").and_then(Value::as_str).unwrap_or(""),
                            "protocolVersion": proto,
                            "requiredProtocolVersion": PROTOCOL_VERSION,
                            "extVersion": client.get("extVersion").and_then(Value::as_str).unwrap_or(""),
                        }));
                    }
                }
            }
        }
        for (cid, entry) in &telemetry.incompatible_clients {
            if !connected_ids.contains(cid.as_str()) && seen_incompat.insert(cid.clone()) {
                incompatible_clients.push(entry.clone());
            }
        }
        let leases: Vec<Value> = live
            .get("leases")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_else(|| {
                clients
                    .iter()
                    .map(|c| {
                        json!({
                            "client_id": c["client_id"],
                            "profile": c["profile"],
                            "protocolVersion": c["protocolVersion"],
                            "lastPoll": c["lastPoll"],
                            "capabilities": c["capabilities"],
                        })
                    })
                    .collect()
            });
        let last_fallback = live
            .get("lastFallback")
            .filter(|v| !v.is_null())
            .cloned()
            .or(telemetry.last_fallback)
            .unwrap_or(Value::Null);
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({
                "connected": !clients.is_empty(),
                "lastPoll": freshest["lastPoll"],
                "secondsAgo": freshest["lastPoll"].as_f64().map(|last| (now_seconds() - last).max(0.0)),
                "clients": clients,
                "pendingCommands": pending_commands,
                "totalCommands": total_commands,
                "extensionPath": extension_path,
                "chromeMajor": freshest["chromeMajor"].as_u64().unwrap_or(0),
                "servedExtVersion": served_ext_version,
                "lockedOutClients": locked_out_clients,
                "incompatibleClients": incompatible_clients,
                "localBrowser": local_browser_json,
                "protocolVersion": PROTOCOL_VERSION,
                "clientProtocolVersion": freshest["protocolVersion"].as_i64().unwrap_or(0),
                "capabilities": freshest["capabilities"].as_array().cloned().unwrap_or_default(),
                "profile": freshest["profile"].as_str().unwrap_or(""),
                "leases": leases,
                "lastFallback": last_fallback,
            }),
            request_id,
        ));
    }
    if path == "/api/v4/browser/adapters" {
        if !matches!(method, &Method::GET | &Method::HEAD) {
            return None;
        }
        let Some(owner) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let live = match bridge_status_for_read(routes, owner).await {
            Ok(status) => status,
            Err(error) => return Some(bridge_error(method, error, request_id)),
        };
        let clients = live["clients"].as_array().cloned().unwrap_or_default();
        let requested_cid = query_param(query, "clientId")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let selected_client = if let Some(ref cid) = requested_cid {
            match clients
                .iter()
                .find(|c| c.get("client_id").and_then(Value::as_str) == Some(cid.as_str()))
            {
                Some(client) => Some(client),
                None => {
                    return Some(v4_bad_request(
                        method,
                        "clientId is not connected for this user",
                        path,
                        request_id,
                    ));
                }
            }
        } else {
            clients.iter().max_by(|left, right| {
                left["lastPoll"]
                    .as_f64()
                    .unwrap_or(0.0)
                    .total_cmp(&right["lastPoll"].as_f64().unwrap_or(0.0))
            })
        };
        let data_dir = routes.data_dir();
        let project_root = routes.project_root();
        let config_dir = routes.config_dir();
        let mut rows = crate::spawn_blocking(move || {
            site_packs::load_offline_adapter_rows_from(&data_dir, &project_root, &config_dir)
        })
        .await
        .unwrap_or_default();
        let mut available_count = 0usize;
        if let Some(client) = selected_client {
            let client_id = client
                .get("client_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let proto = client
                .get("protocolVersion")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let client_caps: HashSet<&str> = client
                .get("capabilities")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            for row in &mut rows {
                let mut required = BTreeSet::new();
                if let Some(cmds) = row.get("commands").and_then(Value::as_array) {
                    for cmd in cmds {
                        if let Some(req_caps) =
                            cmd.get("required_capabilities").and_then(Value::as_array)
                        {
                            for cap in req_caps.iter().filter_map(Value::as_str) {
                                required.insert(cap.to_owned());
                            }
                        }
                    }
                }
                let missing: Vec<String> = required
                    .into_iter()
                    .filter(|cap| !client_caps.contains(cap.as_str()))
                    .collect();
                let healthy = proto >= PROTOCOL_VERSION && missing.is_empty();
                if healthy {
                    available_count += 1;
                }
                if let Some(obj) = row.as_object_mut() {
                    obj.insert(
                        "health".to_owned(),
                        json!({
                            "status": if healthy { "ready" } else { "degraded" },
                            "healthy": healthy,
                            "missing_capabilities": missing,
                            "client_id": client_id,
                            "protocol_version": proto,
                        }),
                    );
                }
            }
        }
        let count = rows.len();
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({
                "adapters": rows,
                "count": count,
                "available_count": available_count,
            }),
            request_id,
        ));
    }
    if matches!(path, "/api/v4/browser/test" | "/api/v4/browser/clients") {
        if !matches!(method, &Method::GET | &Method::HEAD) {
            return None;
        }
        let Some(owner) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let live = match bridge_status_for_read(routes, owner).await {
            Ok(status) => status,
            Err(error) => return Some(bridge_error(method, error, request_id)),
        };
        if path.ends_with("/clients") {
            return Some(v4_conditional_read_response(
                method,
                headers,
                &json!({"clients": live["clients"]}),
                request_id,
            ));
        }
        let clients = live["clients"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let requested = query_param(query, "clientId").filter(|id| !id.is_empty());
        let selected = clients.iter().find(|client| {
            requested
                .as_ref()
                .is_none_or(|id| client["client_id"] == *id)
        });
        if requested.is_some() && selected.is_none() {
            return Some(v4_bad_request(
                method,
                "clientId is not connected for this user",
                path,
                request_id,
            ));
        }
        let status = json!({"connected":selected.is_some(), "lastPoll":selected.map(|client| &client["lastPoll"]),
            "clients":clients, "pendingCommands":live["pendingCommands"], "commandIds":[]});
        let (code, body) = match selected {
            Some(client) => (
                StatusCode::OK,
                json!({"ok":true,"status":status,
                "client_id":client["client_id"],"profile":client["profile"]}),
            ),
            None => (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"ok":false,"status":status,
                "error":"Extension not connected","request_id":request_id}),
            ),
        };
        return Some(browser_domain_json_response(
            method, code, &body, request_id,
        ));
    }
    if path == "/api/v4/browser/credit-hub-quota" {
        if !matches!(method, &Method::GET | &Method::HEAD) {
            return None;
        }
        let Some(owner) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let live = match bridge_status_for_read(routes, owner).await {
            Ok(status) => status,
            Err(error) => return Some(bridge_error(method, error, request_id)),
        };
        let selected = query_param(query, "clientId");
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({"quota": live["clients"].as_array().and_then(|clients| clients.iter().find(|client|
                selected.as_ref().is_none_or(|id| client["client_id"] == *id) && !client["creditHubQuota"].is_null()
            )).map(|client| &client["creditHubQuota"])}),
            request_id,
        ));
    }
    if path != ACCESS_PATH {
        return None;
    }
    if matches!(method, &Method::GET | &Method::HEAD) {
        let Some(owner_id) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let tenant_id = principal.and_then(|ctx| ctx.tenant_id.as_deref());
        let file_path = store_path(routes);
        let doc = match load_doc_async(&file_path).await {
            Ok(doc) => doc,
            Err(detail) => return Some(v4_internal_error(method, &detail, path, request_id)),
        };
        let policy = read_policy_from_doc(&doc, owner_id, tenant_id);
        return Some(v4_conditional_read_response(
            method, headers, &policy, request_id,
        ));
    }

    if *method != Method::PUT {
        return None;
    }

    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let tenant_id = principal.and_then(|ctx| ctx.tenant_id.clone());
    let user_id = owner_id.to_string();

    let parsed = match parse_json_body(body, headers, false, false, Some(EXACT_FIELDS)) {
        Ok(map) => map,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };

    let denials_val = parsed
        .get("read_denied_domains")
        .or_else(|| parsed.get("readDeniedDomains"));
    let denials: Option<Vec<String>> = match denials_val {
        None | Some(Value::Null) => None,
        Some(Value::Array(arr)) => {
            let mut set = BTreeSet::new();
            for item in arr {
                let norm = normalize_domain(&value_to_string(Some(item)));
                if !norm.is_empty() {
                    set.insert(norm);
                }
            }
            Some(set.into_iter().collect())
        }
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "read_denied_domains must be an array",
                path,
                request_id,
            ));
        }
    };

    let grants_val = parsed
        .get("write_grants")
        .or_else(|| parsed.get("writeGrants"));
    let incoming_grants: Option<Vec<Map<String, Value>>> = match grants_val {
        None | Some(Value::Null) => None,
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(obj) = item.as_object() else {
                    return Some(v4_bad_request(
                        method,
                        "each write grant must be an object",
                        path,
                        request_id,
                    ));
                };
                out.push(obj.clone());
            }
            Some(out)
        }
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "write_grants must be an array",
                path,
                request_id,
            ));
        }
    };

    let revoke_obj = match parsed.get("revoke") {
        None | Some(Value::Null) => None,
        Some(Value::Object(obj)) => Some(obj.clone()),
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "revoke must be an object",
                path,
                request_id,
            ));
        }
    };

    let file_path = store_path(routes);

    let grant = match parsed.get("grant") {
        None | Some(Value::Null) => None,
        Some(Value::Object(row)) => Some(row.clone()),
        _ => {
            return Some(v4_bad_request(
                method,
                "grant must be an object",
                path,
                request_id,
            ))
        }
    };
    let live_clients = if grant.is_some()
        || incoming_grants
            .as_ref()
            .is_some_and(|rows| !rows.is_empty())
    {
        match bridge_status(routes, owner_id).await {
            Ok(value) => value["clients"].as_array().cloned().unwrap_or_default(),
            Err(error) => return Some(bridge_error(method, error, request_id)),
        }
    } else {
        Vec::new()
    };

    let granted_by = principal
        .map(|ctx| {
            if let Some(oid) = ctx.owner_user_id {
                oid.to_string()
            } else {
                ctx.name.clone()
            }
        })
        .unwrap_or_else(|| user_id.clone());

    let result = crate::spawn_blocking(move || {
        update_json_file_atomic(
            &file_path,
            json!({}),
            false,
            |current| -> Result<(Option<Value>, Value), String> {
                let mut root = match current {
                    Value::Object(map) => map,
                    _ => Map::new(),
                };
                let users_val = root
                    .entry("users".to_owned())
                    .or_insert_with(|| Value::Object(Map::new()));
                if !users_val.is_object() {
                    *users_val = Value::Object(Map::new());
                }
                let Some(users) = users_val.as_object_mut() else {
                    return Err("invalid browser access users map".to_owned());
                };
                let ukey = owner_policy_key(owner_id, tenant_id.as_deref());
                let row_val = users
                    .entry(ukey)
                    .or_insert_with(|| json!({"read_denied_domains": [], "write_grants": []}));
                if !row_val.is_object() {
                    *row_val = json!({"read_denied_domains": [], "write_grants": []});
                }
                let Some(row) = row_val.as_object_mut() else {
                    return Err("invalid browser access policy row".to_owned());
                };

                let mut mutated = false;
                let is_connected = |cid: &str, profile: &str| {
                    live_clients
                        .iter()
                        .any(|client| client["client_id"] == cid && client["profile"] == profile)
                };
                if let Some(ref grant) = grant {
                    let domain = normalize_domain(&value_to_string(
                        grant.get("domain").or_else(|| grant.get("host")),
                    ));
                    let cid =
                        value_to_string(grant.get("client_id").or_else(|| grant.get("clientId")));
                    let profile = value_to_string(grant.get("profile"));
                    if domain.is_empty() || !is_connected(&cid, &profile) {
                        return Err(
                            "Grant requires a domain and a connected browser device and profile."
                                .into(),
                        );
                    }
                    let rows = row
                        .entry("write_grants")
                        .or_insert_with(|| json!([]))
                        .as_array_mut()
                        .ok_or_else(|| "Browser grants could not be verified.".to_owned())?;
                    rows.retain(|prior| {
                        !tofu_browser::access::grant_matches(prior, &domain, &cid, &profile)
                    });
                    rows.push(json!({"domain":domain,"client_id":cid,"profile":profile,
                        "granted_by":granted_by,"granted_at":now_seconds(),"last_used_at":0.0}));
                    mutated = true;
                }
                if let Some(denies) = denials {
                    row.insert(
                        "read_denied_domains".to_owned(),
                        Value::Array(denies.into_iter().map(Value::String).collect()),
                    );
                    mutated = true;
                }
                if let Some(grants_list) = incoming_grants {
                    let now = now_seconds();
                    let mut normalized = Vec::with_capacity(grants_list.len());
                    for grant in &grants_list {
                        let domain = normalize_domain(&value_to_string(grant.get("domain")));
                        let cid = value_to_string(
                            grant.get("client_id").or_else(|| grant.get("clientId")),
                        );
                        if domain.is_empty() || cid.is_empty() {
                            return Err("each write grant requires domain and client_id".to_owned());
                        }
                        let profile = value_to_string(grant.get("profile"));
                        let existing = row
                            .get("write_grants")
                            .and_then(Value::as_array)
                            .is_some_and(|prior| {
                                prior.iter().any(|item| {
                                    tofu_browser::access::grant_matches(
                                        item, &domain, &cid, &profile,
                                    )
                                })
                            });
                        if !existing && !is_connected(&cid, &profile) {
                            return Err(
                                "Grant requires a connected browser device and profile.".into()
                            );
                        }
                        let g_by_raw = value_to_string(grant.get("granted_by"));
                        let g_by = if !g_by_raw.is_empty() {
                            g_by_raw
                        } else if !granted_by.is_empty() {
                            granted_by.clone()
                        } else {
                            user_id.clone()
                        };
                        let granted_at = match value_to_f64(grant.get("granted_at")) {
                            v if v > 0.0 => v,
                            _ => now,
                        };
                        let last_used_at = value_to_f64(grant.get("last_used_at"));
                        normalized.push(json!({
                            "domain": domain,
                            "client_id": cid,
                            "profile": profile,
                            "granted_by": g_by,
                            "granted_at": granted_at,
                            "last_used_at": last_used_at,
                        }));
                    }
                    row.insert("write_grants".to_owned(), Value::Array(normalized));
                    mutated = true;
                }
                if let Some(revoke) = revoke_obj {
                    let host = normalize_domain(&value_to_string(revoke.get("domain")));
                    if host.is_empty() {
                        return Err("revoke requires a non-empty valid domain".to_owned());
                    }
                    let cid =
                        value_to_string(revoke.get("client_id").or_else(|| revoke.get("clientId")));
                    let profile = value_to_string(revoke.get("profile"));
                    let grants_val = row
                        .entry("write_grants".to_owned())
                        .or_insert_with(|| Value::Array(Vec::new()));
                    if let Some(arr) = grants_val.as_array_mut() {
                        let before = arr.len();
                        arr.retain(|g| {
                            let Some(obj) = g.as_object() else {
                                return true;
                            };
                            let same_domain = value_to_string(obj.get("domain")) == host;
                            let same_cid =
                                cid.is_empty() || value_to_string(obj.get("client_id")) == cid;
                            let same_prof = profile.is_empty()
                                || value_to_string(obj.get("profile")) == profile;
                            !(same_domain && same_cid && same_prof)
                        });
                        if arr.len() != before {
                            mutated = true;
                        }
                    }
                }

                let next_doc = Value::Object(root);
                let projected = read_policy_from_doc(&next_doc, owner_id, tenant_id.as_deref());
                if mutated {
                    Ok((Some(next_doc), projected))
                } else {
                    Ok((None, projected))
                }
            },
        )
    })
    .await;

    match result {
        Ok(Ok(policy)) => Some(v4_json_response(
            method,
            StatusCode::OK,
            &policy,
            request_id,
        )),
        Ok(Err(JsonFileError::Mutator(detail))) => {
            Some(v4_bad_request(method, &detail, path, request_id))
        }
        Ok(Err(JsonFileError::Io(msg) | JsonFileError::Corrupt(msg))) => {
            Some(v4_internal_error(method, &msg, path, request_id))
        }
        Err(_) => Some(v4_internal_error(
            method,
            "Failed to update browser access policy",
            path,
            request_id,
        )),
    }
}

fn status_peer_is_loopback(peer_ip: Option<IpAddr>) -> bool {
    peer_ip.is_none_or(tofu_contracts::net::is_loopback_or_mapped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{local_admin_context, AuthContext};
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use std::net::Ipv4Addr;
    use std::sync::Arc;

    struct StubStore;
    impl ApiStoragePort for StubStore {
        fn query(&self, _: &str, _: &Map<String, Value>) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
        fn command(
            &self,
            _: &str,
            _: &Map<String, Value>,
            _: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({}))
        }
    }

    fn principal(scopes: &[&str]) -> AuthContext {
        AuthContext {
            key_id: "k".into(),
            name: "u".into(),
            scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: String::new(),
            tenant_id: None,
        }
    }

    #[tokio::test]
    async fn open_extensions_requires_admin_and_rejects_forwarded_or_tunnel_headers() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(Arc::new(StubStore)).with_data_dir(tmp.path());
        let loopback = Some(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let remote = Some(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 10)));
        let member = principal(&["chat", "agents:browser"]);
        let admin = principal(&["admin"]);
        let open = local_admin_context();

        for (label, peer, hdrs, actor) in [
            ("non-admin loopback", loopback, HeaderMap::new(), &member),
            ("admin remote peer", remote, HeaderMap::new(), &admin),
            ("open remote peer", remote, HeaderMap::new(), &open),
        ] {
            let resp = handle(
                &routes,
                &Method::POST,
                "/api/v4/browser/open-extensions",
                None,
                &hdrs,
                b"",
                peer,
                Some(actor),
                "req",
            )
            .await
            .unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{label}");
        }

        for (header_name, header_val) in [
            ("x-forwarded-for", "203.0.113.5"),
            ("forwarded", "for=203.0.113.5"),
            ("x-real-ip", "203.0.113.5"),
            ("x-forwarded-host", "example.com"),
            ("x-forwarded-proto", "https"),
            ("cf-connecting-ip", "203.0.113.5"),
            ("cf-ray", "abc123-SJC"),
            ("host", "demo-tunnel.trycloudflare.com"),
        ] {
            let mut hdrs = HeaderMap::new();
            hdrs.insert(
                HeaderName::from_bytes(header_name.as_bytes()).unwrap(),
                HeaderValue::from_str(header_val).unwrap(),
            );
            let resp = handle(
                &routes,
                &Method::POST,
                "/api/v4/browser/open-extensions",
                None,
                &hdrs,
                b"",
                loopback,
                Some(&admin),
                "req",
            )
            .await
            .unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{header_name}");
        }
    }

    #[test]
    fn status_peer_is_loopback_handles_ipv4_mapped_ipv6() {
        assert!(status_peer_is_loopback(None));
        assert!(status_peer_is_loopback(Some("127.0.0.1".parse().unwrap())));
        assert!(status_peer_is_loopback(Some("::1".parse().unwrap())));
        assert!(status_peer_is_loopback(Some(
            "::ffff:127.0.0.1".parse().unwrap()
        )));
        assert!(!status_peer_is_loopback(Some(
            "::ffff:1.1.1.1".parse().unwrap()
        )));
        assert!(!status_peer_is_loopback(Some(
            "::ffff:10.0.0.1".parse().unwrap()
        )));
    }

    #[tokio::test]
    async fn browser_manifest_and_load_doc_reject_symlink_fifo_and_oversize() {
        let tmp = tempfile::tempdir().unwrap();
        let limit = crate::MAX_NATIVE_JSON_BODY_BYTES;

        // 1. served_ext_version_cached
        let ok_root = tmp.path().join("ok");
        std::fs::create_dir_all(ok_root.join("browser_extension")).unwrap();
        let ok_manifest = ok_root.join("browser_extension/manifest.json");
        std::fs::write(&ok_manifest, r#"{"version":"1.2.3"}"#).unwrap();
        assert_eq!(served_ext_version_cached(&ok_root), "1.2.3");

        let big_root = tmp.path().join("big");
        std::fs::create_dir_all(big_root.join("browser_extension")).unwrap();
        let prefix = r#"{"version":"9.9.9","pad":""#;
        let suffix = r#""}"#;
        std::fs::write(
            big_root.join("browser_extension/manifest.json"),
            format!(
                "{prefix}{}{suffix}",
                "a".repeat(limit + 1 - prefix.len() - suffix.len())
            ),
        )
        .unwrap();
        assert_eq!(served_ext_version_cached(&big_root), "");

        // 2. load_doc_async: NotFound -> Ok({}), valid JSON -> Ok(doc), corrupt/oversize/symlink/FIFO -> Err (fail closed).
        let missing_doc = tmp.path().join("missing.json");
        assert_eq!(load_doc_async(&missing_doc).await.unwrap(), json!({}));

        let ok_doc = tmp.path().join("doc.json");
        std::fs::write(&ok_doc, r#"{"k":"v"}"#).unwrap();
        assert_eq!(load_doc_async(&ok_doc).await.unwrap(), json!({"k": "v"}));

        let corrupt_doc = tmp.path().join("corrupt.json");
        std::fs::write(&corrupt_doc, b"{not valid json").unwrap();
        assert!(load_doc_async(&corrupt_doc).await.is_err());

        let big_doc = tmp.path().join("big_doc.json");
        std::fs::write(
            &big_doc,
            format!(
                "{prefix}{}{suffix}",
                "a".repeat(limit + 1 - prefix.len() - suffix.len())
            ),
        )
        .unwrap();
        assert!(load_doc_async(&big_doc).await.is_err());

        #[cfg(unix)]
        {
            let link_root = tmp.path().join("link");
            std::fs::create_dir_all(link_root.join("browser_extension")).unwrap();
            std::os::unix::fs::symlink(
                &ok_manifest,
                link_root.join("browser_extension/manifest.json"),
            )
            .unwrap();
            assert_eq!(served_ext_version_cached(&link_root), "");

            let fifo_root = tmp.path().join("fifo");
            std::fs::create_dir_all(fifo_root.join("browser_extension")).unwrap();
            let fifo_m = fifo_root.join("browser_extension/manifest.json");
            crate::test_fs_helpers::make_fifo(&fifo_m);
            let fr = fifo_root.clone();
            let ver = crate::test_fs_helpers::run_sync_no_fifo_block(
                &fifo_m,
                false,
                "served_ext_version_cached FIFO",
                move || served_ext_version_cached(&fr),
            );
            assert_eq!(ver, "");

            let link_doc = tmp.path().join("link_doc.json");
            std::os::unix::fs::symlink(&ok_doc, &link_doc).unwrap();
            assert!(load_doc_async(&link_doc).await.is_err());

            let fifo_doc = tmp.path().join("fifo_doc.json");
            crate::test_fs_helpers::make_fifo(&fifo_doc);
            let val = crate::test_fs_helpers::run_async_no_fifo_block(
                &fifo_doc,
                false,
                "load_doc_async FIFO",
                load_doc_async(&fifo_doc),
            )
            .await;
            assert!(val.is_err());
        }
    }

    #[tokio::test]
    async fn browser_access_fails_closed_on_corrupt_file_and_rejects_empty_revoke_domain() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(Arc::new(StubStore)).with_data_dir(tmp.path());
        let admin = principal(&["admin"]);
        let mut hdrs = HeaderMap::new();
        hdrs.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );

        // Missing file -> 200 empty policy.
        let empty_resp = handle(
            &routes,
            &Method::GET,
            ACCESS_PATH,
            None,
            &HeaderMap::new(),
            b"",
            None,
            Some(&admin),
            "r1",
        )
        .await
        .unwrap();
        assert_eq!(empty_resp.status(), StatusCode::OK);

        // Corrupt existing file -> 500 fail closed (not empty {}).
        std::fs::create_dir_all(routes.config_dir()).unwrap();
        let path = store_path(&routes);
        std::fs::write(&path, b"{corrupt").unwrap();
        let corrupt_resp = handle(
            &routes,
            &Method::GET,
            ACCESS_PATH,
            None,
            &HeaderMap::new(),
            b"",
            None,
            Some(&admin),
            "r2",
        )
        .await
        .unwrap();
        assert_eq!(corrupt_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

        // Valid policy with one grant; empty revoke.domain -> 400 and does NOT mutate file.
        let initial = json!({
            "users": {
                "1": {
                    "read_denied_domains": [],
                    "write_grants": [{
                        "domain": "example.com",
                        "client_id": "c1",
                        "profile": "p1",
                        "granted_by": "1",
                        "granted_at": 100.0,
                        "last_used_at": 0.0
                    }]
                }
            }
        });
        std::fs::write(&path, serde_json::to_vec(&initial).unwrap()).unwrap();
        let bad_revoke = handle(
            &routes,
            &Method::PUT,
            ACCESS_PATH,
            None,
            &hdrs,
            br#"{"revoke":{"domain":""}}"#,
            None,
            Some(&admin),
            "r3",
        )
        .await
        .unwrap();
        assert_eq!(bad_revoke.status(), StatusCode::BAD_REQUEST);
        let after = load_doc_async(&path).await.unwrap();
        assert_eq!(
            after["users"]["1"]["write_grants"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
}
