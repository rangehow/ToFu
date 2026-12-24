//! Native Rust handlers for owner-scoped MCP server configuration & idle
//! introspection routes (mirrors `packages/tofu-front-rs/host/src/routes` + `packages/tofu-mcp/src/{config,transport}.py`):
//! - `GET` / `HEAD` `/api/v4/mcp/servers` (when 0 servers configured or all
//!   configured servers are disabled and no recent bridge activity)
//! - `POST` `/api/v4/mcp/servers` (owner config upsert; the live bridge must
//!   own Overleaf and Xuecheng settings)
//! - `DELETE` `/api/v4/mcp/servers/{name}` (when non-split and server is absent
//!   or disabled with no recent bridge activity)
//! - `PUT` `/api/v4/mcp/servers/{name}/tools` (when non-split and server is
//!   absent -> 404 or disabled with no recent bridge activity)
//! - `GET` / `HEAD` `/api/v4/mcp/tools` (when 0 enabled servers and no recent
//!   bridge activity)
//! - `GET` / `HEAD` `/api/v4/mcp/catalog` (curated catalog + custom cards when
//!   0 enabled servers and no recent bridge activity)
//!
//! Any enabled MCP server or recent connect/install activity falls through
//! cleanly to Python's live `MCPBridge`.

use crate::auth::AuthContext;
use crate::routes::database_panel::{read_regular_nofollow_to_string_bounded, BoundedReadError};
use crate::routes::execution::McpSettingsSnapshot;
use crate::routes::http_client;
use crate::routes::{
    now_seconds, parse_json_body, percent_decode_segment, percent_encode_component, query_param,
    require_owner_id, update_json_file_atomic, v4_bad_request, v4_conditional_read_response,
    v4_internal_error, v4_json_response, v4_not_found, v4_problem_with_code, v4_unauthorized,
    JsonFileError, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};
use tofu_model_routing::catalog_overlay::{
    active_catalog_overlay, merge_mcp_catalog_with_overlay, CatalogOverlay,
};

const MCP_CATALOG_JSON: &str = include_str!("mcp_catalog.json");

const PUBLIC_CONFIG_FIELDS: &[&str] = &[
    "command",
    "args",
    "transport",
    "enabled",
    "description",
    "timeout",
];

fn base_catalog_doc() -> &'static Value {
    static DOC: OnceLock<Value> = OnceLock::new();
    DOC.get_or_init(|| serde_json::from_str(MCP_CATALOG_JSON).unwrap_or_else(|_| json!({})))
}

pub(crate) fn catalog_doc() -> Arc<Value> {
    type CacheSlot = (Option<Arc<CatalogOverlay>>, Arc<Value>);
    static MERGED: OnceLock<RwLock<Option<CacheSlot>>> = OnceLock::new();
    let cache = MERGED.get_or_init(|| RwLock::new(None));
    let active = active_catalog_overlay();
    if let Ok(guard) = cache.read() {
        if let Some((cached_ov, cached_doc)) = guard.as_ref() {
            let same = match (cached_ov, &active) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            };
            if same {
                return Arc::clone(cached_doc);
            }
        }
    }
    let merged = Arc::new(merge_mcp_catalog_with_overlay(
        base_catalog_doc(),
        active.as_deref(),
    ));
    if let Ok(mut guard) = cache.write() {
        *guard = Some((active, Arc::clone(&merged)));
    }
    merged
}

pub(crate) fn catalog_entry(server_id: &str) -> Option<Map<String, Value>> {
    catalog_doc()
        .get("catalog")
        .and_then(Value::as_array)?
        .iter()
        .rfind(|entry| entry.get("id").and_then(Value::as_str) == Some(server_id))
        .and_then(Value::as_object)
        .cloned()
}

pub(crate) fn config_path(routes: &NativeRoutes, owner_user_id: i64) -> PathBuf {
    routes
        .config_dir()
        .join("mcp_servers")
        .join(format!("{owner_user_id}.json"))
}

async fn settings_snapshot(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
    config: &Map<String, Value>,
) -> Option<McpSettingsSnapshot> {
    let snapshot = match (principal, routes.task_execution()) {
        (Some(principal), Some(port)) => {
            let principal = principal.clone();
            let port = port.clone();
            crate::spawn_blocking(move || port.mcp_settings_snapshot(&principal))
                .await
                .ok()?
                .ok()?
        }
        _ => None,
    };
    snapshot.or_else(|| (!has_any_enabled_server(config)).then(McpSettingsSnapshot::default))
}

fn settings_unavailable(method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
    crate::routes::v4_problem_with_code(
        method,
        StatusCode::SERVICE_UNAVAILABLE,
        "mcp_runtime_unavailable",
        "The owner MCP Settings snapshot is unavailable.",
        path,
        request_id,
    )
}

fn live_settings_required(method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
    crate::routes::v4_problem_with_code(
        method,
        StatusCode::CONFLICT,
        "mcp_live_state_unavailable",
        "The native MCP owner cannot save Overleaf or Xuecheng settings.",
        path,
        request_id,
    )
}

fn apply_cached_status(row: &mut Value, settings: &McpSettingsSnapshot, name: &str) {
    if let Some(live) = settings.servers.get(name) {
        row["connected"] = json!(true);
        row["parked"] = json!(live.parked);
        row["tools_count"] = json!(live.tool_names.len());
        row["server_version"] = json!(live.server_version);
        row["server_impl_name"] = json!(live.server_impl_name);
        row["protocol_version"] = json!(live.protocol_version);
        row["compatibility_notice"] = json!(live.compatibility_notice);
    }
    row["breaker"] = settings.breaker.get(name).cloned().unwrap_or(Value::Null);
    row["cred_health"] = settings
        .cred_health
        .get(name)
        .cloned()
        .unwrap_or(Value::Null);
}

fn load_config_at(path: &Path) -> Option<Map<String, Value>> {
    match read_regular_nofollow_to_string_bounded(path, crate::MAX_NATIVE_JSON_BODY_BYTES) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(map)) => Some(map),
            _ => None,
        },
        Err(BoundedReadError::NotFound) => Some(Map::new()),
        Err(_) => None,
    }
}

pub(crate) fn load_config(routes: &NativeRoutes, owner_user_id: i64) -> Option<Map<String, Value>> {
    let path = config_path(routes, owner_user_id);
    load_config_at(&path)
}

pub(crate) async fn load_config_async(
    routes: &NativeRoutes,
    owner_user_id: i64,
) -> Option<Map<String, Value>> {
    let path = config_path(routes, owner_user_id);
    crate::spawn_blocking(move || load_config_at(&path))
        .await
        .ok()
        .flatten()
}

pub(crate) fn is_overleaf_or_xuecheng(name: &str, cfg: &Map<String, Value>) -> bool {
    let lowered = name.to_ascii_lowercase();
    if lowered.contains("overleaf") || lowered.contains("xuecheng") {
        return true;
    }
    let cmd = cfg
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let url = cfg
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    cmd.contains("overleaf")
        || cmd.contains("xuecheng")
        || url.contains("overleaf")
        || url.contains("xuecheng")
}

pub(crate) fn has_any_enabled_server(config: &Map<String, Value>) -> bool {
    config.values().any(|v| {
        v.as_object()
            .map(|o| o.get("enabled").and_then(Value::as_bool).unwrap_or(true))
            .unwrap_or(true)
    })
}

pub(crate) fn normalize_transport(cfg: &Map<String, Value>) -> String {
    let raw = cfg
        .get("transport")
        .and_then(Value::as_str)
        .unwrap_or("stdio")
        .trim()
        .to_ascii_lowercase();
    let raw = if raw.is_empty() {
        "stdio"
    } else {
        raw.as_str()
    };
    match raw {
        "http" | "https" | "streamable_http" | "streamablehttp" => "streamable-http".to_owned(),
        other => other.to_owned(),
    }
}

fn is_valid_transport(t: &str) -> bool {
    matches!(t, "stdio" | "sse" | "streamable-http")
}

pub(crate) fn is_stdio(t: &str) -> bool {
    !matches!(t, "sse" | "streamable-http")
}

// ── Upstream package parsing, version comparison & registry lookup ──────

const MCP_LATEST_CACHE_TTL: Duration = Duration::from_secs(3600);
const MCP_LATEST_CACHE_MAX_SIZE: usize = 256;
const MCP_REGISTRY_TIMEOUT_SECS: u64 = 15;
const MCP_REGISTRY_MAX_BYTES: usize = 2 * 1024 * 1024;
const MCP_UPDATES_CONCURRENCY: usize = 6;

const NPM_DIST_TAGS: &[&str] = &["latest", "next", "beta", "alpha", "canary", "nightly"];
const NPX_VALUE_FLAGS: &[&str] = &["-p", "--package", "-c", "--call"];
const UVX_VALUE_FLAGS: &[&str] = &[
    "--with",
    "--python",
    "--index-url",
    "--default-index",
    "--extra-index-url",
    "--find-links",
    "--index",
    "--exclude-newer",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VersionKey {
    pub(crate) release: Vec<String>,
    pub(crate) pre: (i64, String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PackageRef {
    pub(crate) source: String,
    pub(crate) package: String,
    pub(crate) extras: String,
    pub(crate) current: String,
    pub(crate) pinned: bool,
    pub(crate) arg_index: usize,
}

fn version_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\d+(?:\.\d+)*)(.*)$").expect("valid version regex"))
}

fn pre_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[-._]?(dev|alpha|a|beta|b|rc|post)[-._]?(\d*)").expect("valid pre regex")
    })
}

fn pypi_from_spec_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(concat!(
            r"^([A-Za-z0-9](?:[A-Za-z0-9._-]*[A-Za-z0-9])?)",
            r"(\[[^\]]*\])?",
            r"\s*(==|>=|<=|~=|!=|>|<)?",
            r"\s*([^,;\s]+)?$"
        ))
        .expect("valid pypi from-spec regex")
    })
}

fn mcp_latest_cache() -> &'static Mutex<HashMap<String, (Instant, String)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, String)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn int_text(text: &str) -> String {
    let trimmed = text.trim_start_matches('0');
    if trimmed.is_empty() {
        "0".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn cmp_int(a: &str, b: &str) -> Ordering {
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

fn pre_rank(tag: &str) -> i64 {
    match tag {
        "dev" => -4,
        "a" | "alpha" => -3,
        "b" | "beta" => -2,
        "rc" => -1,
        "post" => 1,
        _ => 0,
    }
}

pub(crate) fn lstrip_v(text: &str) -> &str {
    text.trim_start_matches(['v', 'V'])
}

pub(crate) fn parse_version(value: &str) -> Option<VersionKey> {
    let text = lstrip_v(value.trim());
    if text.is_empty() {
        return None;
    }
    let captures = version_re().captures(text)?;
    let release = captures[1].split('.').map(int_text).collect();
    let rest = captures[2].to_ascii_lowercase();
    let mut pre = (0, "0".to_owned());
    if !rest.is_empty() {
        let found = pre_re().captures(&rest)?;
        let number = &found[2];
        pre = (
            pre_rank(&found[1]),
            if number.is_empty() {
                "0".to_owned()
            } else {
                int_text(number)
            },
        );
    }
    Some(VersionKey { release, pre })
}

pub(crate) fn compare_versions(a: &str, b: &str) -> Option<i32> {
    let key_a = parse_version(a)?;
    let key_b = parse_version(b)?;
    let width = key_a.release.len().max(key_b.release.len());
    let padded = |release: &[String]| {
        let mut out = release.to_vec();
        out.resize(width, "0".to_owned());
        out
    };
    let (rel_a, rel_b) = (padded(&key_a.release), padded(&key_b.release));
    let release = rel_a
        .iter()
        .zip(&rel_b)
        .map(|(x, y)| cmp_int(x, y))
        .find(|o| *o != Ordering::Equal)
        .unwrap_or(Ordering::Equal);
    let ordering = release.then_with(|| {
        key_a
            .pre
            .0
            .cmp(&key_b.pre.0)
            .then_with(|| cmp_int(&key_a.pre.1, &key_b.pre.1))
    });
    Some(match ordering {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    })
}

fn parse_npm_token(token: &str) -> Option<(String, String, bool)> {
    if token.is_empty() {
        return None;
    }
    let at = if token.starts_with('@') {
        let slash = token.find('/')?;
        token[slash..].find('@').map(|i| i + slash)
    } else {
        token.find('@')
    };
    let Some(at) = at else {
        return Some((token.to_owned(), String::new(), false));
    };
    let (package, tag) = (&token[..at], &token[at + 1..]);
    if package.is_empty() || tag.is_empty() {
        return None;
    }
    let first_digit = tag.chars().next().is_some_and(|c| c.is_ascii_digit());
    if NPM_DIST_TAGS.contains(&tag) || !first_digit {
        return Some((package.to_owned(), String::new(), false));
    }
    Some((package.to_owned(), tag.to_owned(), true))
}

fn parse_pypi_spec(spec: &str) -> Option<(String, String, String, bool)> {
    let text = spec.trim();
    if text.is_empty() {
        return None;
    }
    if ["/", "./", "../", "~"].iter().any(|p| text.starts_with(p))
        || text.contains('/')
        || [".whl", ".tar.gz", ".zip"]
            .iter()
            .any(|s| text.ends_with(s))
    {
        return None;
    }
    let found = pypi_from_spec_re().captures(text)?;
    let group = |i: usize| found.get(i).map(|m| m.as_str()).unwrap_or_default();
    let (package, extras, op, version) = (group(1), group(2), group(3), group(4));
    if op == "==" && !version.is_empty() {
        return Some((
            package.to_owned(),
            extras.to_owned(),
            version.to_owned(),
            true,
        ));
    }
    Some((package.to_owned(), extras.to_owned(), String::new(), false))
}

fn first_positional(args: &[String], value_flags: &[&str]) -> Option<usize> {
    let mut skip_next = false;
    for (index, token) in args.iter().enumerate() {
        if skip_next {
            skip_next = false;
            continue;
        }
        if token == "--" {
            continue;
        }
        if value_flags.contains(&token.as_str()) {
            skip_next = true;
            continue;
        }
        if token.starts_with('-') {
            continue;
        }
        return Some(index);
    }
    None
}

fn config_args(config: &Map<String, Value>) -> Vec<String> {
    match config.get("args") {
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn command_basename(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "";
    }
    trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed)
}

pub(crate) fn parse_package_ref(config: &Map<String, Value>) -> Result<PackageRef, &'static str> {
    if !is_stdio(&normalize_transport(config)) {
        return Err("remote-transport");
    }
    let raw_cmd = config.get("command").and_then(Value::as_str).unwrap_or("");
    let command = command_basename(raw_cmd);
    let args = config_args(config);
    match command {
        "npx" => {
            let index = first_positional(&args, NPX_VALUE_FLAGS).ok_or("no-package")?;
            let (package, current, pinned) = parse_npm_token(&args[index]).ok_or("no-package")?;
            Ok(PackageRef {
                source: "npm".to_owned(),
                package,
                extras: String::new(),
                current,
                pinned,
                arg_index: index,
            })
        }
        "uvx" => {
            let (index, parsed) = if let Some(from_at) = args.iter().position(|a| a == "--from") {
                if from_at + 1 >= args.len() {
                    return Err("no-package");
                }
                (from_at + 1, parse_pypi_spec(&args[from_at + 1]))
            } else {
                let index = first_positional(&args, UVX_VALUE_FLAGS).ok_or("no-package")?;
                let token = args[index].strip_suffix("@latest").unwrap_or(&args[index]);
                (index, parse_pypi_spec(token))
            };
            let (package, extras, current, pinned) = parsed.ok_or("local-path")?;
            Ok(PackageRef {
                source: "pypi".to_owned(),
                package,
                extras,
                current,
                pinned,
                arg_index: index,
            })
        }
        _ => Err("unsupported-launcher"),
    }
}

pub(crate) fn build_updated_args(
    config: &Map<String, Value>,
    reference: &PackageRef,
    latest: &str,
) -> Vec<String> {
    let mut args = config_args(config);
    if reference.arg_index < args.len() {
        if reference.source == "npm" {
            args[reference.arg_index] = format!("{}@{latest}", reference.package);
        } else {
            args[reference.arg_index] =
                format!("{}{}=={latest}", reference.package, reference.extras);
            while let Some(at) = args.iter().position(|a| a == "--exclude-newer") {
                let end = (at + 2).min(args.len());
                args.drain(at..end);
            }
        }
    }
    args
}

fn quote_npm(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"_.-~@".contains(&byte) {
            out.push(byte as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

pub(crate) async fn fetch_latest_version(source: &str, package: &str, refresh: bool) -> String {
    let cache_key = format!("{source}:{package}");
    {
        let mut cache = mcp_latest_cache().lock().unwrap_or_else(|p| p.into_inner());
        if refresh {
            cache.remove(&cache_key);
        } else if let Some((ts, ver)) = cache.get(&cache_key).cloned() {
            if Instant::now().duration_since(ts) < MCP_LATEST_CACHE_TTL {
                return ver;
            }
            cache.remove(&cache_key);
        }
    }
    let url = match source {
        "pypi" => format!(
            "https://pypi.org/pypi/{}/json",
            percent_encode_component(package)
        ),
        "npm" => format!("https://registry.npmjs.org/{}/latest", quote_npm(package)),
        _ => return String::new(),
    };
    let req_headers = [
        ("Accept".to_owned(), "application/json".to_owned()),
        ("User-Agent".to_owned(), "tofu-front-host".to_owned()),
    ];
    let Ok(resp) = http_client::request_bytes(
        "GET",
        &url,
        &req_headers,
        None,
        MCP_REGISTRY_TIMEOUT_SECS,
        true,
        MCP_REGISTRY_MAX_BYTES,
    )
    .await
    else {
        return String::new();
    };
    if resp.status != 200 {
        return String::new();
    }
    let Ok(Value::Object(data)) = serde_json::from_slice::<Value>(&resp.body) else {
        return String::new();
    };
    let version = if source == "pypi" {
        data.get("info")
            .and_then(Value::as_object)
            .and_then(|info| info.get("version"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned()
    } else {
        data.get("version")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned()
    };
    if version.is_empty() || parse_version(&version).is_none() {
        return String::new();
    }
    {
        let now = Instant::now();
        let mut cache = mcp_latest_cache().lock().unwrap_or_else(|p| p.into_inner());
        if cache.len() >= MCP_LATEST_CACHE_MAX_SIZE && !cache.contains_key(&cache_key) {
            cache.retain(|_, (ts, _)| now.duration_since(*ts) < MCP_LATEST_CACHE_TTL);
            if cache.len() >= MCP_LATEST_CACHE_MAX_SIZE {
                if let Some(oldest_key) = cache
                    .iter()
                    .min_by_key(|(_, (ts, _))| *ts)
                    .map(|(k, _)| k.clone())
                {
                    cache.remove(&oldest_key);
                }
            }
        }
        cache.insert(cache_key, (now, version.clone()));
    }
    version
}

async fn check_server_update(srv_cfg: &Map<String, Value>, live_version: &str) -> Value {
    let reference = match parse_package_ref(srv_cfg) {
        Ok(reference) => reference,
        Err(reason) => return json!({ "updatable": false, "reason": reason }),
    };
    let latest = fetch_latest_version(&reference.source, &reference.package, false).await;
    let mut current = reference.current.clone();
    if current.is_empty() && !live_version.is_empty() && parse_version(live_version).is_some() {
        current = lstrip_v(live_version.trim()).to_owned();
    }
    let update_available = if !latest.is_empty() && !current.is_empty() {
        json!(compare_versions(&latest, &current).is_some_and(|n| n > 0))
    } else {
        Value::Null
    };
    json!({
        "updatable": true,
        "source": reference.source,
        "package": reference.package,
        "pinned": reference.pinned,
        "current": current,
        "latest": latest,
        "update_available": update_available,
        "error": if latest.is_empty() { "lookup-failed" } else { "" },
    })
}

fn extract_placeholders(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i + 3 < bytes.len() {
        if bytes[i] == b'$' && bytes[i + 1] == b'{' {
            if let Some(rel_end) = raw[i + 2..].find('}') {
                let var = &raw[i + 2..i + 2 + rel_end];
                if is_valid_placeholder_name(var) {
                    out.push(var.to_owned());
                    i = i + 2 + rel_end + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
    out
}

fn is_valid_placeholder_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_exact_placeholder(raw: &str) -> bool {
    let t = raw.trim();
    t.starts_with("${") && t.ends_with('}') && is_valid_placeholder_name(&t[2..t.len() - 1])
}

fn redact_url(url: &str) -> String {
    let Some((base, query)) = url.split_once('?') else {
        return url.to_owned();
    };
    if query.is_empty() {
        return base.to_owned();
    }
    let mut parts = Vec::new();
    for pair in query.split('&') {
        if let Some((key, val)) = pair.split_once('=') {
            if is_exact_placeholder(val) {
                parts.push(format!("{key}={val}"));
            } else if val.is_empty() {
                parts.push(format!("{key}="));
            } else {
                parts.push(format!("{key}=***"));
            }
        } else {
            parts.push(pair.to_owned());
        }
    }
    format!("{base}?{}", parts.join("&"))
}

fn mask_header_literal(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = String::new();
    let mut chunk_start = 0usize;
    let mut i = 0usize;
    while i + 3 < bytes.len() {
        if bytes[i] == b'$' && bytes[i + 1] == b'{' {
            if let Some(rel_end) = value[i + 2..].find('}') {
                let var = &value[i + 2..i + 2 + rel_end];
                if is_valid_placeholder_name(var) {
                    let chunk = &value[chunk_start..i];
                    if !chunk.is_empty() {
                        if chunk.chars().count() <= 8 && chunk.contains(' ') {
                            out.push_str(chunk);
                        } else {
                            out.push_str("***");
                        }
                    }
                    out.push_str("${");
                    out.push_str(var);
                    out.push('}');
                    i = i + 2 + rel_end + 1;
                    chunk_start = i;
                    continue;
                }
            }
        }
        i += 1;
    }
    let tail = &value[chunk_start..];
    if !tail.is_empty() {
        if tail.chars().count() <= 8 && tail.contains(' ') {
            out.push_str(tail);
        } else {
            out.push_str("***");
        }
    }
    out
}

fn redact_config(cfg: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in cfg {
        if PUBLIC_CONFIG_FIELDS.contains(&k.as_str()) {
            out.insert(k.clone(), v.clone());
        }
    }
    if let Some(Value::Object(headers)) = cfg.get("headers") {
        if !headers.is_empty() {
            let mut hmap = Map::new();
            for (k, v) in headers {
                let raw = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                hmap.insert(k.clone(), Value::String(mask_header_literal(&raw)));
            }
            out.insert("headers".to_owned(), Value::Object(hmap));
        }
    }
    if let Some(url) = cfg
        .get("url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.insert("url".to_owned(), Value::String(redact_url(url)));
    }
    out
}

fn header_env_keys(cfg: &Map<String, Value>) -> Vec<String> {
    let mut keys = BTreeSet::new();
    if let Some(Value::Object(headers)) = cfg.get("headers") {
        for v in headers.values() {
            let raw = match v {
                Value::String(s) => s.as_str(),
                _ => continue,
            };
            for k in extract_placeholders(raw) {
                keys.insert(k);
            }
        }
    }
    if let Some(url) = cfg.get("url").and_then(Value::as_str) {
        for k in extract_placeholders(url) {
            keys.insert(k);
        }
    }
    keys.into_iter().collect()
}

fn stored_env_keys(cfg: &Map<String, Value>) -> Vec<String> {
    cfg.get("env")
        .and_then(Value::as_object)
        .map(|env| {
            env.iter()
                .filter_map(|(k, v)| {
                    v.as_str()
                        .filter(|s| !s.trim().is_empty())
                        .map(|_| k.clone())
                })
                .collect()
        })
        .unwrap_or_default()
}

fn disabled_tools_list(cfg: &Map<String, Value>) -> Vec<String> {
    cfg.get("disabled_tools")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn owner_has_enabled_servers(routes: &NativeRoutes, owner_user_id: i64) -> Option<bool> {
    let config = load_config(routes, owner_user_id)?;
    Some(has_any_enabled_server(&config))
}

pub fn claims_mutation(method: &Method, path: &str) -> bool {
    if *method == Method::POST
        && (path == "/api/v4/mcp/servers" || path == "/api/v4/mcp/catalog/uninstall")
    {
        return true;
    }
    if let Some(rest) = path.strip_prefix("/api/v4/mcp/servers/") {
        if *method == Method::DELETE && !rest.is_empty() && !rest.contains('/') {
            return true;
        }
        if *method == Method::PUT {
            if let Some(name) = rest.strip_suffix("/tools") {
                return !name.is_empty() && !name.contains('/');
            }
        }
    }
    false
}

#[inline(never)]
pub fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    // GET /api/v4/mcp/catalog/install/status
    if path == "/api/v4/mcp/catalog/install/status"
        && matches!(method, &Method::GET | &Method::HEAD)
    {
        let Some(owner) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let server_id = query_param(query, "id")
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        if server_id.is_empty() {
            return Some(v4_bad_request(
                method,
                "server id is required",
                path,
                request_id,
            ));
        }
        let Some(config) = load_config_async(routes, owner).await else {
            return Some(settings_unavailable(method, path, request_id));
        };
        if !config.contains_key(&server_id) {
            return Some(v4_not_found(
                method,
                &format!("Unknown server: {server_id}"),
                path,
                request_id,
            ));
        }
        if let (Some(principal), Some(port)) = (principal, routes.task_execution()) {
            let principal = principal.clone();
            let port = port.clone();
            if let Ok(Ok(Some(snapshot))) =
                crate::spawn_blocking(move || port.mcp_settings_snapshot(&principal)).await
            {
                if let Some(live) = snapshot.servers.get(&server_id) {
                    return Some(v4_conditional_read_response(
                        method,
                        headers,
                        &json!({
                            "status": "ready",
                            "id": server_id,
                            "tools_count": live.tool_names.len(),
                            "tool_names": live.tool_names,
                        }),
                        request_id,
                    ));
                }
            }
        }
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({ "status": "unknown", "id": server_id }),
            request_id,
        ));
    }

    // GET /api/v4/mcp/updates
    if path == "/api/v4/mcp/updates" && matches!(method, &Method::GET | &Method::HEAD) {
        let Some(owner) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let Some(config) = load_config_async(routes, owner).await else {
            return Some(settings_unavailable(method, path, request_id));
        };
        if config.is_empty() {
            return Some(v4_conditional_read_response(
                method,
                headers,
                &json!({ "updates": {}, "checked_at": now_seconds() }),
                request_id,
            ));
        }
        let live_versions: HashMap<String, String> = match (principal, routes.task_execution()) {
            (Some(principal), Some(port)) => {
                let principal = principal.clone();
                let port = port.clone();
                crate::spawn_blocking(move || port.mcp_settings_snapshot(&principal))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .flatten()
                    .map(|snap| {
                        snap.servers
                            .into_iter()
                            .filter(|(_, srv)| !srv.server_version.is_empty())
                            .map(|(name, srv)| (name, srv.server_version))
                            .collect()
                    })
                    .unwrap_or_default()
            }
            _ => HashMap::new(),
        };

        let mut join_set = tokio::task::JoinSet::new();
        let entries: Vec<(String, Value, String)> = config
            .into_iter()
            .map(|(name, val)| {
                let live_ver = live_versions.get(&name).cloned().unwrap_or_default();
                (name, val, live_ver)
            })
            .collect();
        let mut items = entries.into_iter();
        for _ in 0..MCP_UPDATES_CONCURRENCY {
            if let Some((name, val, live_ver)) = items.next() {
                join_set.spawn(async move {
                    let verdict = match val.as_object() {
                        Some(srv_cfg) => check_server_update(srv_cfg, &live_ver).await,
                        None => json!({ "updatable": false, "reason": "check-error" }),
                    };
                    (name, verdict)
                });
            }
        }
        let mut updates = Map::new();
        while let Some(joined) = join_set.join_next().await {
            if let Ok((name, verdict)) = joined {
                updates.insert(name, verdict);
            }
            if let Some((name, val, live_ver)) = items.next() {
                join_set.spawn(async move {
                    let verdict = match val.as_object() {
                        Some(srv_cfg) => check_server_update(srv_cfg, &live_ver).await,
                        None => json!({ "updatable": false, "reason": "check-error" }),
                    };
                    (name, verdict)
                });
            }
        }
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({ "updates": Value::Object(updates), "checked_at": now_seconds() }),
            request_id,
        ));
    }

    // POST /api/v4/mcp/catalog/uninstall
    if path == "/api/v4/mcp/catalog/uninstall" && *method == Method::POST {
        let Some(owner) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let data = match parse_json_body(body, headers, false, false, Some(&["id", "purge"])) {
            Ok(m) => m,
            Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
        };
        let server_id = data
            .get("id")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        let purge = match data.get("purge") {
            Some(Value::Bool(b)) => *b,
            Some(Value::Number(n)) => n.as_i64() != Some(0) && n.as_f64() != Some(0.0),
            Some(Value::String(s)) => !s.is_empty(),
            _ => false,
        };
        if server_id.is_empty() {
            return Some(v4_bad_request(
                method,
                "server id is required",
                path,
                request_id,
            ));
        }
        let Some(config) = load_config_async(routes, owner).await else {
            return Some(settings_unavailable(method, path, request_id));
        };
        if let Some(existing) = config.get(&server_id).and_then(Value::as_object) {
            if is_overleaf_or_xuecheng(&server_id, existing) {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::CONFLICT,
                    "mcp_live_state_unavailable",
                    "Manage this enabled server through its native MCP runtime",
                    path,
                    request_id,
                ));
            }
            let is_enabled = existing
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            if is_enabled {
                if let (Some(principal), Some(port)) = (principal, routes.task_execution()) {
                    let principal = principal.clone();
                    let port = port.clone();
                    let sid = server_id.clone();
                    if purge {
                        let result =
                            crate::spawn_blocking(move || port.remove_mcp_server(&principal, &sid))
                                .await;
                        return Some(match result {
                            Ok(Ok(mut receipt)) => {
                                if let Some(obj) = receipt.as_object_mut() {
                                    obj.entry("purged".to_owned()).or_insert(Value::Bool(true));
                                }
                                v4_json_response(method, StatusCode::OK, &receipt, request_id)
                            }
                            Ok(Err(error)) => crate::routes::v4_problem(
                                method,
                                error.status,
                                &error.code,
                                &error.title,
                                &error.detail,
                                path,
                                request_id,
                            ),
                            Err(_) => settings_unavailable(method, path, request_id),
                        });
                    }
                    let disconnect = crate::spawn_blocking(move || {
                        port.disconnect_configured_mcp(&principal, Some(&sid))
                    })
                    .await;
                    match disconnect {
                        Ok(Ok(_)) => {}
                        Ok(Err(error)) => {
                            return Some(crate::routes::v4_problem(
                                method,
                                error.status,
                                &error.code,
                                &error.title,
                                &error.detail,
                                path,
                                request_id,
                            ));
                        }
                        Err(_) => return Some(settings_unavailable(method, path, request_id)),
                    }
                } else {
                    return Some(v4_problem_with_code(
                        method,
                        StatusCode::CONFLICT,
                        "mcp_live_state_unavailable",
                        "Manage this enabled server through its native MCP runtime",
                        path,
                        request_id,
                    ));
                }
            }
        }
        let cpath = config_path(routes, owner);
        let sid_clone = server_id.clone();
        if purge {
            let res = crate::spawn_blocking(move || {
                update_json_file_atomic(
                    &cpath,
                    Value::Object(Map::new()),
                    true,
                    move |current| -> Result<(Option<Value>, ()), String> {
                        let mut map = match current {
                            Value::Object(m) => m,
                            _ => return Err("MCP config is not a JSON object".to_owned()),
                        };
                        if map.remove(&sid_clone).is_some() {
                            Ok((Some(Value::Object(map)), ()))
                        } else {
                            Ok((None, ()))
                        }
                    },
                )
            })
            .await;
            match res {
                Ok(Ok(())) => {
                    return Some(v4_json_response(
                        method,
                        StatusCode::OK,
                        &json!({
                            "message": format!("Uninstalled {server_id}"),
                            "purged": true,
                        }),
                        request_id,
                    ));
                }
                _ => {
                    return Some(v4_internal_error(
                        method,
                        "Failed to remove MCP server configuration",
                        path,
                        request_id,
                    ));
                }
            }
        }
        let res = crate::spawn_blocking(move || {
            update_json_file_atomic(
                &cpath,
                Value::Object(Map::new()),
                true,
                move |current| -> Result<(Option<Value>, bool), String> {
                    let mut map = match current {
                        Value::Object(m) => m,
                        _ => return Err("MCP config is not a JSON object".to_owned()),
                    };
                    let Some(Value::Object(row)) = map.get_mut(&sid_clone) else {
                        return Ok((None, false));
                    };
                    row.insert("enabled".to_owned(), Value::Bool(false));
                    Ok((Some(Value::Object(map)), true))
                },
            )
        })
        .await;
        match res {
            Ok(Ok(true)) => {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "message": format!("{server_id} disabled (credentials kept for re-enable)"),
                        "purged": false,
                    }),
                    request_id,
                ));
            }
            Ok(Ok(false)) => {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "message": format!("{server_id} was not installed"),
                        "purged": false,
                    }),
                    request_id,
                ));
            }
            _ => {
                return Some(v4_internal_error(
                    method,
                    "Failed to update MCP server configuration",
                    path,
                    request_id,
                ));
            }
        }
    }
    // GET /api/v4/mcp/servers
    if path == "/api/v4/mcp/servers" && matches!(method, &Method::GET | &Method::HEAD) {
        let Some(owner) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let Some(config) = load_config_async(routes, owner).await else {
            return Some(settings_unavailable(method, path, request_id));
        };
        let Some(settings) = settings_snapshot(routes, principal, &config).await else {
            return Some(settings_unavailable(method, path, request_id));
        };
        let mut servers = Vec::with_capacity(config.len());
        for (name, val) in &config {
            let Some(srv_cfg) = val.as_object() else {
                continue;
            };
            let has_env = srv_cfg
                .get("env")
                .and_then(Value::as_object)
                .is_some_and(|e| !e.is_empty());
            let disabled = disabled_tools_list(srv_cfg);
            let mut row = json!({
                "name": name,
                "config": Value::Object(redact_config(srv_cfg)),
                "has_env": has_env,
                "header_env_keys": header_env_keys(srv_cfg),
                "enabled": srv_cfg.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                "connected": false,
                "parked": false,
                "tools_count": 0,
                "tool_names": [],
                "disabled_tools": disabled,
                "enabled_tools_count": 0,
                "server_version": "",
                "server_impl_name": "",
                "protocol_version": "",
                "compatibility_notice": null,
                "breaker": null,
                "cred_health": null,
            });
            if let Some(live) = settings.servers.get(name) {
                row["tool_names"] = json!(live.tool_names);
                row["enabled_tools_count"] = json!(live
                    .tool_names
                    .iter()
                    .filter(|tool| !disabled.contains(tool))
                    .count());
            }
            apply_cached_status(&mut row, &settings, name);
            servers.push(row);
        }
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({ "servers": servers }),
            request_id,
        ));
    }

    // GET /api/v4/mcp/tools
    if path == "/api/v4/mcp/tools" && matches!(method, &Method::GET | &Method::HEAD) {
        let Some(owner) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let inventory = match (
            load_config_async(routes, owner).await,
            principal,
            routes.task_execution(),
        ) {
            (Some(config), _, _) if !has_any_enabled_server(&config) => {
                Some(crate::routes::execution::McpToolInventory::default())
            }
            (Some(_), Some(principal), Some(port)) => {
                let principal = principal.clone();
                let port = port.clone();
                crate::spawn_blocking(move || port.mcp_tool_inventory(&principal))
                    .await
                    .ok()
                    .flatten()
            }
            _ => None,
        };
        let Some(inventory) = inventory else {
            return Some(crate::routes::v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "mcp_runtime_unavailable",
                "The owner MCP tool inventory is unavailable.",
                path,
                request_id,
            ));
        };
        let server = query_param(query, "server").unwrap_or_default();
        let server = server.trim();
        let tools: Vec<_> = inventory
            .tools
            .into_iter()
            .filter(|tool| server.is_empty() || tool.server == server)
            .collect();
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({
                "tools": tools,
                "total": tools.len(),
                "servers_connected": inventory.servers_connected,
            }),
            request_id,
        ));
    }

    // GET /api/v4/mcp/catalog
    if path == "/api/v4/mcp/catalog" && matches!(method, &Method::GET | &Method::HEAD) {
        let Some(owner) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let Some(config) = load_config_async(routes, owner).await else {
            return Some(settings_unavailable(method, path, request_id));
        };
        let Some(settings) = settings_snapshot(routes, principal, &config).await else {
            return Some(settings_unavailable(method, path, request_id));
        };
        let doc = catalog_doc();
        let curated = doc
            .get("catalog")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let cat_custom = doc
            .get("cat_custom")
            .and_then(Value::as_str)
            .unwrap_or("custom");
        let health_probe = doc
            .get("health_probe_contract")
            .cloned()
            .unwrap_or_else(|| json!({}));

        let mut entries = Vec::with_capacity(curated.len() + config.len());
        let mut catalog_ids = HashSet::new();
        for item in curated {
            let Some(mut obj) = item.as_object().cloned() else {
                continue;
            };
            let sid = obj
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            catalog_ids.insert(sid.clone());
            let srv_cfg = config.get(&sid).and_then(Value::as_object);
            let installed = srv_cfg.is_some();
            let env_keys = srv_cfg.map(stored_env_keys).unwrap_or_default();
            let disabled = srv_cfg.map(disabled_tools_list).unwrap_or_default();
            obj.insert("installed".to_owned(), Value::Bool(installed));
            obj.insert("connected".to_owned(), Value::Bool(false));
            obj.insert("parked".to_owned(), Value::Bool(false));
            obj.insert("tools_count".to_owned(), Value::from(0));
            obj.insert(
                "disabled_tools".to_owned(),
                Value::Array(disabled.into_iter().map(Value::String).collect()),
            );
            obj.insert("server_version".to_owned(), Value::String(String::new()));
            obj.insert("server_impl_name".to_owned(), Value::String(String::new()));
            obj.insert("protocol_version".to_owned(), Value::String(String::new()));
            obj.insert("compatibility_notice".to_owned(), Value::Null);
            obj.insert(
                "stored_env_keys".to_owned(),
                Value::Array(env_keys.into_iter().map(Value::String).collect()),
            );
            obj.insert("breaker".to_owned(), Value::Null);
            obj.insert("cred_health".to_owned(), Value::Null);
            let mut row = Value::Object(obj);
            apply_cached_status(&mut row, &settings, &sid);
            entries.push(row);
        }
        for (sid, val) in &config {
            if catalog_ids.contains(sid) {
                continue;
            }
            let Some(srv_cfg) = val.as_object() else {
                continue;
            };
            let env_keys = stored_env_keys(srv_cfg);
            let env_specs: Vec<Value> = env_keys
                .iter()
                .map(|k| json!({ "key": k, "label": k, "required": false, "secret": true }))
                .collect();
            let redacted = redact_config(srv_cfg);
            let desc = srv_cfg
                .get("description")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("Custom MCP server (from mcp_servers.json)");
            let mut row = json!({
                "id": sid,
                "name": sid,
                "description": desc,
                "icon": "🔌",
                "category": cat_custom,
                "command": srv_cfg.get("command").and_then(Value::as_str).unwrap_or(""),
                "args": srv_cfg.get("args").cloned().unwrap_or_else(|| json!([])),
                "transport": srv_cfg.get("transport").and_then(Value::as_str).unwrap_or("stdio"),
                "env_specs": env_specs,
                "url": srv_cfg.get("url").and_then(Value::as_str).unwrap_or(""),
                "headers": redacted.get("headers").cloned().unwrap_or_else(|| json!({})),
                "tags": ["custom"],
                "custom": true,
                "installed": true,
                "connected": false,
                "parked": false,
                "tools_count": 0,
                "disabled_tools": disabled_tools_list(srv_cfg),
                "server_version": "",
                "server_impl_name": "",
                "protocol_version": "",
                "compatibility_notice": null,
                "stored_env_keys": env_keys,
                "breaker": null,
                "cred_health": null,
            });
            apply_cached_status(&mut row, &settings, sid);
            entries.push(row);
        }
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({
                "catalog": entries,
                "health_probe_contract": health_probe,
                "mcp_tool_summary": settings.tool_summary,
            }),
            request_id,
        ));
    }

    // POST /api/v4/mcp/servers
    if path == "/api/v4/mcp/servers" && *method == Method::POST {
        let Some(owner) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let mut data = match parse_json_body(body, headers, false, false, None) {
            Ok(m) => m,
            Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
        };
        let name = data
            .remove("name")
            .and_then(|v| v.as_str().map(|s| s.trim().to_owned()))
            .unwrap_or_default();
        if name.is_empty() {
            return Some(v4_bad_request(
                method,
                "Server name is required",
                path,
                request_id,
            ));
        }
        let transport = normalize_transport(&data);
        if !is_valid_transport(&transport) {
            return Some(v4_bad_request(
                method,
                &format!(
                    "Unknown transport '{transport}'. Expected one of: sse, stdio, streamable-http"
                ),
                path,
                request_id,
            ));
        }
        data.insert("transport".to_owned(), Value::String(transport.clone()));
        if is_stdio(&transport)
            && !data
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
        {
            return Some(v4_bad_request(
                method,
                "command is required for stdio transport",
                path,
                request_id,
            ));
        }
        if !is_stdio(&transport)
            && !data
                .get("url")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
        {
            return Some(v4_bad_request(
                method,
                &format!("url is required for {transport} transport"),
                path,
                request_id,
            ));
        }
        if let Some(hdrs) = data.get("headers") {
            if !hdrs.is_null() && !hdrs.is_object() {
                return Some(v4_bad_request(
                    method,
                    "headers must be an object",
                    path,
                    request_id,
                ));
            }
        }
        if is_overleaf_or_xuecheng(&name, &data) {
            return Some(live_settings_required(method, path, request_id));
        }

        enum SaveError {
            BadConfig,
            NeedsLiveState,
        }
        let cpath = config_path(routes, owner);
        let name_clone = name.clone();
        match update_json_file_atomic(
            &cpath,
            Value::Object(Map::new()),
            true,
            move |current| -> Result<(Option<Value>, ()), SaveError> {
                let Value::Object(mut map) = current else {
                    return Err(SaveError::BadConfig);
                };
                if map
                    .get(&name_clone)
                    .and_then(Value::as_object)
                    .is_some_and(|existing| is_overleaf_or_xuecheng(&name_clone, existing))
                {
                    return Err(SaveError::NeedsLiveState);
                }
                map.insert(name_clone, Value::Object(data));
                Ok((Some(Value::Object(map)), ()))
            },
        ) {
            Ok(()) => {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({ "message": format!("Server \"{name}\" configured") }),
                    request_id,
                ));
            }
            Err(JsonFileError::Mutator(SaveError::NeedsLiveState)) => {
                return Some(live_settings_required(method, path, request_id));
            }
            Err(JsonFileError::Mutator(SaveError::BadConfig)) => {
                return Some(v4_bad_request(
                    method,
                    "MCP config is not a JSON object",
                    path,
                    request_id,
                ));
            }
            Err(_) => {
                return Some(v4_internal_error(
                    method,
                    "Failed to save MCP server configuration",
                    path,
                    request_id,
                ));
            }
        }
    }

    // DELETE /api/v4/mcp/servers/{name}
    if *method == Method::DELETE {
        if let Some(raw_name) = path.strip_prefix("/api/v4/mcp/servers/") {
            if !raw_name.is_empty() && !raw_name.contains('/') {
                let name = percent_decode_segment(raw_name)?;
                let Some(owner) = require_owner_id(principal) else {
                    return Some(v4_unauthorized(method, path, request_id));
                };
                if let (Some(principal), Some(port)) = (principal, routes.task_execution()) {
                    let principal = principal.clone();
                    let port = port.clone();
                    let result =
                        crate::spawn_blocking(move || port.remove_mcp_server(&principal, &name))
                            .await;
                    return Some(match result {
                        Ok(Ok(receipt)) => {
                            v4_json_response(method, StatusCode::OK, &receipt, request_id)
                        }
                        Ok(Err(error)) => crate::routes::v4_problem(
                            method,
                            error.status,
                            &error.code,
                            &error.title,
                            &error.detail,
                            path,
                            request_id,
                        ),
                        Err(_) => settings_unavailable(method, path, request_id),
                    });
                }
                let Some(config) = load_config_async(routes, owner).await else {
                    return Some(settings_unavailable(method, path, request_id));
                };
                if let Some(existing) = config.get(&name).and_then(Value::as_object) {
                    if existing
                        .get("enabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(true)
                        || is_overleaf_or_xuecheng(&name, existing)
                    {
                        return Some(v4_problem_with_code(
                            method,
                            StatusCode::CONFLICT,
                            "mcp_live_state_unavailable",
                            "Manage this enabled server through its native MCP runtime",
                            path,
                            request_id,
                        ));
                    }
                }
                let cpath = config_path(routes, owner);
                let name_clone = name.clone();
                let update_res = crate::spawn_blocking(move || {
                    update_json_file_atomic(
                        &cpath,
                        Value::Object(Map::new()),
                        true,
                        move |current| -> Result<(Option<Value>, ()), String> {
                            let mut map = match current {
                                Value::Object(m) => m,
                                _ => return Err("MCP config is not a JSON object".to_owned()),
                            };
                            if map.remove(&name_clone).is_some() {
                                Ok((Some(Value::Object(map)), ()))
                            } else {
                                Ok((None, ()))
                            }
                        },
                    )
                })
                .await;
                match update_res {
                    Ok(Ok(())) => {
                        return Some(v4_json_response(
                            method,
                            StatusCode::OK,
                            &json!({
                                "message": format!("Server \"{name}\" removed"),
                                "execution": { "state": "not_split" },
                            }),
                            request_id,
                        ));
                    }
                    Ok(Err(_)) | Err(_) => {
                        return Some(v4_internal_error(
                            method,
                            "Failed to remove MCP server configuration",
                            path,
                            request_id,
                        ));
                    }
                }
            }
        }
    }

    // PUT /api/v4/mcp/servers/{name}/tools
    if *method == Method::PUT {
        if let Some(rest) = path.strip_prefix("/api/v4/mcp/servers/") {
            if let Some(raw_name) = rest.strip_suffix("/tools") {
                if !raw_name.is_empty() && !raw_name.contains('/') {
                    let name = percent_decode_segment(raw_name)?;
                    let Some(owner) = require_owner_id(principal) else {
                        return Some(v4_unauthorized(method, path, request_id));
                    };
                    let data = match parse_json_body(
                        body,
                        headers,
                        false,
                        false,
                        Some(&["disabled_tools"]),
                    ) {
                        Ok(m) => m,
                        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
                    };
                    let disabled_raw = match data.get("disabled_tools") {
                        None => Vec::new(),
                        Some(Value::Array(arr)) => {
                            let mut set = BTreeSet::new();
                            for item in arr {
                                let Some(s) = item.as_str() else {
                                    return Some(v4_bad_request(
                                        method,
                                        "disabled_tools must be a list of tool names",
                                        path,
                                        request_id,
                                    ));
                                };
                                if s.trim().is_empty() {
                                    return Some(v4_bad_request(
                                        method,
                                        "disabled_tools must be a list of tool names",
                                        path,
                                        request_id,
                                    ));
                                }
                                set.insert(s.to_owned());
                            }
                            set.into_iter().collect::<Vec<_>>()
                        }
                        _ => {
                            return Some(v4_bad_request(
                                method,
                                "disabled_tools must be a list of tool names",
                                path,
                                request_id,
                            ));
                        }
                    };
                    if let (Some(principal), Some(port)) = (principal, routes.task_execution()) {
                        let principal = principal.clone();
                        let port = port.clone();
                        let result = crate::spawn_blocking(move || {
                            port.replace_mcp_tool_filter(&principal, &name, &disabled_raw)
                        })
                        .await;
                        return Some(match result {
                            Ok(Ok(receipt)) => {
                                v4_json_response(method, StatusCode::OK, &receipt, request_id)
                            }
                            Ok(Err(error)) => crate::routes::v4_problem(
                                method,
                                error.status,
                                &error.code,
                                &error.title,
                                &error.detail,
                                path,
                                request_id,
                            ),
                            Err(_) => settings_unavailable(method, path, request_id),
                        });
                    }
                    let Some(config) = load_config_async(routes, owner).await else {
                        return Some(settings_unavailable(method, path, request_id));
                    };
                    let Some(existing) = config.get(&name).and_then(Value::as_object) else {
                        return Some(v4_not_found(
                            method,
                            &format!("Server \"{name}\" not in config"),
                            path,
                            request_id,
                        ));
                    };
                    if has_any_enabled_server(&config) || is_overleaf_or_xuecheng(&name, existing) {
                        return Some(v4_problem_with_code(
                            method,
                            StatusCode::CONFLICT,
                            "mcp_live_state_unavailable",
                            "Manage enabled servers through the native MCP runtime",
                            path,
                            request_id,
                        ));
                    }
                    let cpath = config_path(routes, owner);
                    let name_clone = name.clone();
                    let disabled_clone = disabled_raw.clone();
                    match update_json_file_atomic(
                        &cpath,
                        Value::Object(Map::new()),
                        true,
                        move |current| -> Result<(Option<Value>, bool), String> {
                            let mut map = match current {
                                Value::Object(m) => m,
                                _ => return Err("MCP config is not a JSON object".to_owned()),
                            };
                            let Some(Value::Object(row)) = map.get_mut(&name_clone) else {
                                return Ok((None, false));
                            };
                            row.insert(
                                "disabled_tools".to_owned(),
                                Value::Array(
                                    disabled_clone.into_iter().map(Value::String).collect(),
                                ),
                            );
                            Ok((Some(Value::Object(map)), true))
                        },
                    ) {
                        Ok(true) => {
                            return Some(v4_json_response(
                                method,
                                StatusCode::OK,
                                &json!({
                                    "server": name,
                                    "disabled_tools": disabled_raw,
                                    "mcp_tool_summary": { "servers": [], "total": 0 },
                                    "execution": { "state": "not_split" },
                                }),
                                request_id,
                            ));
                        }
                        Ok(false) => {
                            return Some(v4_not_found(
                                method,
                                &format!("Server \"{name}\" not in config"),
                                path,
                                request_id,
                            ));
                        }
                        Err(_) => {
                            return Some(v4_internal_error(
                                method,
                                "Failed to update MCP tool filter",
                                path,
                                request_id,
                            ));
                        }
                    }
                }
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().expect("json object").clone()
    }

    #[test]
    fn parse_package_ref_handles_npx_uvx_and_non_updatable() {
        // Scoped npx unpinned
        let cfg = obj(json!({
            "transport": "stdio",
            "command": "npx",
            "args": ["-y", "@modelcontextprotocol/server-github"]
        }));
        let r = parse_package_ref(&cfg).expect("npx scoped");
        assert_eq!(r.source, "npm");
        assert_eq!(r.package, "@modelcontextprotocol/server-github");
        assert_eq!(r.current, "");
        assert!(!r.pinned);
        assert_eq!(r.arg_index, 1);

        // Scoped npx pinned with absolute command path
        let cfg = obj(json!({
            "command": "/usr/local/bin/npx",
            "args": ["-y", "-p", "other", "@modelcontextprotocol/server-github@1.2.3"]
        }));
        let r = parse_package_ref(&cfg).expect("npx pinned");
        assert_eq!(r.source, "npm");
        assert_eq!(r.package, "@modelcontextprotocol/server-github");
        assert_eq!(r.current, "1.2.3");
        assert!(r.pinned);
        assert_eq!(r.arg_index, 3);

        // npx dist-tag treated as unpinned
        let cfg = obj(json!({
            "command": "npx",
            "args": ["-y", "mongodb-mcp-server@latest"]
        }));
        let r = parse_package_ref(&cfg).expect("npx latest");
        assert_eq!(r.package, "mongodb-mcp-server");
        assert_eq!(r.current, "");
        assert!(!r.pinned);

        // uvx --from with extras and exact pin
        let cfg = obj(json!({
            "command": "uvx",
            "args": ["--from", "mcp-server-fetch[tls]==0.4.1", "--exclude-newer", "2026-01-01", "mcp-server-fetch"]
        }));
        let r = parse_package_ref(&cfg).expect("uvx from");
        assert_eq!(r.source, "pypi");
        assert_eq!(r.package, "mcp-server-fetch");
        assert_eq!(r.extras, "[tls]");
        assert_eq!(r.current, "0.4.1");
        assert!(r.pinned);
        assert_eq!(r.arg_index, 1);

        // uvx direct with @latest
        let cfg = obj(json!({
            "command": "uvx",
            "args": ["--python", "3.12", "mcp-server-git@latest"]
        }));
        let r = parse_package_ref(&cfg).expect("uvx direct");
        assert_eq!(r.source, "pypi");
        assert_eq!(r.package, "mcp-server-git");
        assert!(!r.pinned);
        assert_eq!(r.arg_index, 2);

        // uvx local path rejected
        let cfg = obj(json!({
            "command": "uvx",
            "args": ["--from", "./local-pkg", "run-mcp"]
        }));
        assert_eq!(parse_package_ref(&cfg), Err("local-path"));

        // Remote transport rejected
        let cfg = obj(json!({
            "transport": "streamable-http",
            "url": "https://example.com/mcp"
        }));
        assert_eq!(parse_package_ref(&cfg), Err("remote-transport"));

        // Unsupported launcher rejected
        let cfg = obj(json!({
            "command": "tofu-overleaf-mcp",
            "args": []
        }));
        assert_eq!(parse_package_ref(&cfg), Err("unsupported-launcher"));

        // Missing package rejected
        let cfg = obj(json!({
            "command": "npx",
            "args": ["-y"]
        }));
        assert_eq!(parse_package_ref(&cfg), Err("no-package"));
    }

    #[test]
    fn build_updated_args_pins_npm_and_pypi_and_strips_exclude_newer() {
        let npm_cfg = obj(json!({
            "command": "npx",
            "args": ["-y", "@modelcontextprotocol/server-github@1.0.0", "--port", "3000"]
        }));
        let npm_ref = parse_package_ref(&npm_cfg).expect("npm ref");
        assert_eq!(
            build_updated_args(&npm_cfg, &npm_ref, "1.5.2"),
            vec![
                "-y",
                "@modelcontextprotocol/server-github@1.5.2",
                "--port",
                "3000"
            ]
        );

        let pypi_cfg = obj(json!({
            "command": "uvx",
            "args": ["--from", "mcp-server-fetch[tls]==0.4.1", "--exclude-newer", "2026-01-01", "mcp-server-fetch"]
        }));
        let pypi_ref = parse_package_ref(&pypi_cfg).expect("pypi ref");
        assert_eq!(
            build_updated_args(&pypi_cfg, &pypi_ref, "0.6.0"),
            vec!["--from", "mcp-server-fetch[tls]==0.6.0", "mcp-server-fetch"]
        );
    }

    #[test]
    fn version_comparison_handles_semvers_prereleases_and_large_numbers() {
        assert_eq!(compare_versions("1.2", "1.2.0"), Some(0));
        assert_eq!(compare_versions("v2.0.0", "2.0.0"), Some(0));
        assert_eq!(compare_versions("1.10.0", "1.2.0"), Some(1));
        assert_eq!(compare_versions("1.2.0", "1.10.0"), Some(-1));
        assert_eq!(compare_versions("1.0.0-alpha.1", "1.0.0-beta.1"), Some(-1));
        assert_eq!(compare_versions("1.0.0-rc.1", "1.0.0"), Some(-1));
        assert_eq!(compare_versions("1.0.0", "1.0.0.post1"), Some(-1));
        assert_eq!(
            compare_versions("99999999999999999999999.1", "99999999999999999999998.9"),
            Some(1)
        );
        assert_eq!(compare_versions("not-a-version", "1.0.0"), None);
        assert_eq!(compare_versions("", "1.0.0"), None);
    }

    #[test]
    fn bounded_nofollow_load_config_at_rejects_symlink_fifo_and_oversized() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("1.json");
        assert_eq!(load_config_at(&path), Some(Map::new()));

        let valid = r#"{"demo":{"command":"npx","args":["-y","demo"]}}"#;
        std::fs::write(&path, valid).unwrap();
        assert_eq!(load_config_at(&path).unwrap().len(), 1);

        let mut oversized = valid.as_bytes().to_vec();
        oversized.resize(crate::MAX_NATIVE_JSON_BODY_BYTES + 1, b' ');
        std::fs::write(&path, &oversized).unwrap();
        assert_eq!(
            load_config_at(&path),
            None,
            "oversized MCP config must be rejected"
        );
        std::fs::remove_file(&path).unwrap();

        #[cfg(unix)]
        {
            use rustix::fs::{open, Mode, OFlags};
            use std::time::Duration;

            let outside = tmp.path().join("outside-mcp.json");
            std::fs::write(&outside, valid).unwrap();
            std::os::unix::fs::symlink(&outside, &path).unwrap();
            assert_eq!(
                load_config_at(&path),
                None,
                "symlink MCP config must be rejected"
            );
            std::fs::remove_file(&path).unwrap();

            let status = std::process::Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap();
            assert!(status.success());
            let path_bg = path.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(load_config_at(&path_bg).is_none());
            });
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(is_none) => assert!(is_none, "FIFO MCP config must be rejected"),
                Err(_) => {
                    let _ = open(
                        &path,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    );
                    let _ = rx.recv_timeout(Duration::from_secs(1));
                    panic!("load_config_at blocked on FIFO");
                }
            }
        }
    }
}
