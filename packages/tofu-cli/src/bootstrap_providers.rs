//! Provider templates, capability inference, SSRF-safe model catalogue
//! discovery, and atomic secret-free provider staging.
//!
//! Replaces `bootstrap_pkg/providers` natively inside `tofu`.

use rustls::pki_types::ServerName;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_manager::datapaths;
use tofu_manager::envpolicy::{self, Env};
use tofu_manager::json::python_pretty;

#[path = "../../tofu-core-utils/src/server_config/lock.rs"]
mod server_config_lock;

const MAX_DISCOVERY_BYTES: usize = 4 * 1024 * 1024;
const MAX_STAGED_MODELS: usize = 1024;
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Minimal built-in bootstrap form scaffolding (overridden by disk tiers).
pub fn builtin_provider_templates() -> Vec<Value> {
    vec![
        json!({
            "key": "anthropic",
            "brand": "claude",
            "category": "official",
            "name": "Anthropic",
            "base_url": "https://api.anthropic.com/v1",
            "models": [
                {"model_id": "fable-5.1",         "capabilities": ["text", "vision", "thinking"]},
                {"model_id": "fable-5",           "capabilities": ["text", "vision", "thinking"]},
                {"model_id": "claude-opus-4-8",   "capabilities": ["text", "vision", "thinking"]},
                {"model_id": "claude-opus-4-7",   "capabilities": ["text", "vision", "thinking"]},
                {"model_id": "claude-sonnet-4-6", "capabilities": ["text", "vision", "thinking"]},
                {"model_id": "claude-haiku-4-5",  "capabilities": ["text", "vision", "cheap"]},
            ]
        }),
        json!({
            "key": "custom",
            "brand": "custom",
            "category": "custom",
            "name": "Custom (OpenAI-compatible)",
            "base_url": "",
            "models": [
                {"model_id": "", "capabilities": ["text"]}
            ]
        }),
    ]
}

/// Resolve the same runtime data directory used by the native launcher.
pub fn bootstrap_data_root(project: &Path, env: &Env) -> PathBuf {
    let project = crate::resolve_project_root(Some(project));
    datapaths::runtime_base(&project, env).join("data")
}

pub(crate) fn configured_data_root(project: &Path) -> Result<PathBuf, String> {
    let env = crate::bootstrap_status::load_dotenv_into_env(project)?;
    Ok(bootstrap_data_root(project, &env))
}

fn cli_data_root(project: &Path, explicit: Option<PathBuf>) -> Option<PathBuf> {
    explicit.or_else(|| {
        configured_data_root(project)
            .inspect_err(|err| eprintln!("Invalid project .env: {err}"))
            .ok()
    })
}

fn in_tree_bundle_template_dirs(base_dir: &Path) -> Vec<PathBuf> {
    let bundles_root = base_dir.join("bundles");
    let Ok(entries) = fs::read_dir(&bundles_root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs.into_iter()
        .map(|d| d.join("provider_templates"))
        .filter(|d| d.is_dir())
        .collect()
}

/// Merge builtin templates with package, deployment, bundle, and user tiers.
pub fn load_provider_templates(
    base_dir: &Path,
    data_root: &Path,
    extra_bundle_dirs: &[PathBuf],
) -> Vec<Value> {
    let mut out = builtin_provider_templates();
    let mut seen: HashMap<String, usize> = HashMap::new();
    for (idx, item) in out.iter().enumerate() {
        if let Some(key) = item.get("key").and_then(Value::as_str) {
            seen.insert(key.to_owned(), idx);
        }
    }

    let mut template_dirs = vec![
        base_dir.join("lib/model_info/data"),
        base_dir.join("static/provider_templates"),
    ];
    let mut seen_bundle_roots: HashSet<PathBuf> = HashSet::new();
    for dir in in_tree_bundle_template_dirs(base_dir)
        .into_iter()
        .chain(extra_bundle_dirs.iter().cloned())
    {
        let canonical = tofu_manager::win32::canonical_path(&dir);
        if seen_bundle_roots.insert(canonical) {
            template_dirs.push(dir);
        }
    }
    template_dirs.push(data_root.join("config/provider_templates"));

    for extras_dir in template_dirs {
        if !extras_dir.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&extras_dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".json"))
            })
            .collect();
        files.sort();
        for fpath in files {
            let fname = fpath
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let raw =
                match crate::companion::read_bounded_file_nofollow(&fpath, MAX_DISCOVERY_BYTES) {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        eprintln!("[bootstrap] Could not read template {fname}: {err}");
                        continue;
                    }
                };
            let text = match String::from_utf8(raw) {
                Ok(t) => t,
                Err(err) => {
                    eprintln!("[bootstrap] Could not read template {fname}: {err}");
                    continue;
                }
            };
            let parsed: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("[bootstrap] Could not read template {fname}: {err}");
                    continue;
                }
            };
            let Some(mut obj) = parsed.as_object().cloned() else {
                continue;
            };
            let Some(key) = obj
                .get("key")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
            else {
                continue;
            };
            let recipes: Vec<Value> =
                if let Some(arr) = obj.get("offering_recipes").and_then(Value::as_array) {
                    arr.iter().filter(|v| v.is_object()).cloned().collect()
                } else if let Some(arr) = obj.get("models").and_then(Value::as_array) {
                    arr.iter().filter(|v| v.is_object()).cloned().collect()
                } else {
                    Vec::new()
                };
            let is_discovery = obj.get("catalog_mode").and_then(Value::as_str) == Some("discovery");
            if recipes.is_empty() && !is_discovery {
                continue;
            }
            obj.insert("models".into(), Value::Array(recipes));
            let val = Value::Object(obj);
            if let Some(&idx) = seen.get(&key) {
                out[idx] = val;
            } else {
                seen.insert(key, out.len());
                out.push(val);
            }
        }
    }
    out
}

/// Infer default capabilities for live model IDs absent from bundled metadata.
pub fn infer_capabilities(model_id: &str) -> Vec<String> {
    let mid = model_id.to_ascii_lowercase();
    let tail = mid.rsplit_once('/').map_or(mid.as_str(), |(_, t)| t);
    if ["embedding", "embed-", "text-embedding"]
        .iter()
        .any(|x| tail.contains(x))
    {
        return vec!["embedding".into()];
    }
    if tail.contains("rerank") {
        return vec!["reranking".into()];
    }
    if [
        "image-gen",
        "image_generation",
        "gpt-image",
        "dall-e",
        "imagen",
        "nano-banana",
        "qwen-image",
    ]
    .iter()
    .any(|x| tail.contains(x))
        || (tail.starts_with("wan") && tail.contains("image"))
    {
        return vec!["image_gen".into()];
    }
    if ["sora", "veo", "kling", "genie-"]
        .iter()
        .any(|x| tail.contains(x))
        || tail.ends_with("-video")
        || tail.contains("-video-")
    {
        return vec!["video_gen".into()];
    }
    if ["-tts", "tts-", "text-to-speech"]
        .iter()
        .any(|x| tail.contains(x))
        || tail == "tts"
    {
        return vec!["tts".into()];
    }
    if ["transcribe", "whisper", "-asr", "speech-to-text"]
        .iter()
        .any(|x| tail.contains(x))
    {
        return vec!["transcription".into()];
    }
    let mut caps = vec!["text".to_owned()];
    if [
        "vision", "-vl", "vl-", "omni", "gemini", "claude", "gpt-4o", "gpt-4.1", "gpt-5",
    ]
    .iter()
    .any(|x| mid.contains(x))
    {
        caps.push("vision".into());
    }
    if [
        "thinking",
        "reasoner",
        "reasoning",
        "deepseek-r1",
        "qwq",
        "o1",
        "o3",
        "o4",
        "gpt-5",
        "claude",
    ]
    .iter()
    .any(|x| mid.contains(x))
    {
        caps.push("thinking".into());
    }
    if ["mini", "nano", "flash", "lite", "haiku", "turbo", "small"]
        .iter()
        .any(|x| mid.contains(x))
    {
        caps.push("cheap".into());
    }
    caps
}

fn has_capability(model: &Value, cap: &str) -> bool {
    model
        .get("capabilities")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(cap)))
}

/// Keep a valid chat model selection; otherwise choose a cheap chat model.
pub fn choose_model(models: &[Value], requested: &str) -> String {
    let chat: Vec<&Value> = models
        .iter()
        .filter(|m| has_capability(m, "text"))
        .collect();
    if !requested.is_empty()
        && chat
            .iter()
            .any(|m| m.get("model_id").and_then(Value::as_str) == Some(requested))
    {
        return requested.to_owned();
    }
    for model in &chat {
        if has_capability(model, "cheap") {
            if let Some(id) = model.get("model_id").and_then(Value::as_str) {
                return id.to_owned();
            }
        }
    }
    chat.first()
        .and_then(|m| m.get("model_id").and_then(Value::as_str))
        .unwrap_or("")
        .to_owned()
}

/// Convert the matching bundled template into persisted bootstrap rows.
pub fn template_models(base_url: &str, templates: &[Value]) -> Vec<Value> {
    let norm = base_url.trim_end_matches('/');
    let Some(template) = templates.iter().find(|tpl| {
        tpl.get("base_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim_end_matches('/')
            == norm
    }) else {
        return Vec::new();
    };
    let mut result = Vec::new();
    let Some(raw_models) = template.get("models").and_then(Value::as_array) else {
        return result;
    };
    for raw in raw_models {
        let Some(mut row) = raw.as_object().cloned() else {
            continue;
        };
        let Some(model_id) = row
            .get("model_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        let caps: Vec<String> = match row.get("capabilities").and_then(Value::as_array) {
            Some(arr) if !arr.is_empty() => arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            _ => infer_capabilities(&model_id),
        };
        let thinking = caps.iter().any(|c| c == "thinking");
        row.insert(
            "capabilities".into(),
            Value::Array(caps.into_iter().map(Value::String).collect()),
        );
        row.entry("aliases").or_insert_with(|| json!([]));
        row.entry("rpm").or_insert_with(|| json!(30));
        row.entry("cost").or_insert_with(|| json!(0.01));
        row.entry("thinking_default")
            .or_insert_with(|| json!(thinking));
        row.insert("catalog_managed".into(), json!(true));
        row.insert("catalog_source".into(), json!("template"));
        result.push(Value::Object(row));
    }
    result
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedHttpUrl {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub path_and_query: String,
}

pub fn parse_http_url(raw: &str) -> Result<ParsedHttpUrl, String> {
    let (scheme, rest) = if let Some(r) = raw.strip_prefix("https://") {
        ("https".to_owned(), r)
    } else if let Some(r) = raw.strip_prefix("http://") {
        ("http".to_owned(), r)
    } else {
        return Err("model endpoint must be an http(s) URL with a hostname".into());
    };
    let (authority, path_and_query) = match rest.find(|c| ['/', '?', '#'].contains(&c)) {
        Some(idx) => {
            let p = &rest[idx..];
            let p = p.split('#').next().unwrap_or("");
            let path = if p.is_empty() {
                "/".to_owned()
            } else if p.starts_with('/') {
                p.to_owned()
            } else {
                format!("/{p}")
            };
            (&rest[..idx], path)
        }
        None => (rest, "/".to_owned()),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err("Invalid base_url".into());
    }
    let default_port = if scheme == "https" { 443 } else { 80 };
    let (host, port) = if authority.starts_with('[') {
        let Some(end) = authority.find(']') else {
            return Err("Invalid base_url".into());
        };
        let host = authority[1..end].to_owned();
        let tail = &authority[end + 1..];
        let port = if tail.is_empty() {
            default_port
        } else if let Some(port_str) = tail.strip_prefix(':') {
            envpolicy::valid_port(port_str).ok_or_else(|| "Invalid URL port".to_owned())?
        } else {
            return Err("Invalid base_url".into());
        };
        (host, port)
    } else if let Some((h, port_str)) = authority.rsplit_once(':') {
        let port = envpolicy::valid_port(port_str).ok_or_else(|| "Invalid URL port".to_owned())?;
        (h.to_owned(), port)
    } else {
        (authority.to_owned(), default_port)
    };
    if host.is_empty() || host.chars().any(|c| c.is_whitespace()) {
        return Err("model endpoint must be an http(s) URL with a hostname".into());
    }
    Ok(ParsedHttpUrl {
        scheme,
        host,
        port,
        path_and_query,
    })
}

fn is_ipv4_private(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 10
        || (o[0] == 172 && (16..=31).contains(&o[1]))
        || (o[0] == 192 && o[1] == 168)
        || (o[0] == 100 && (64..=127).contains(&o[1]))
}

fn is_ipv6_unique_local(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xfe00) == 0xfc00
}

fn is_private_or_mapped(ip: IpAddr) -> bool {
    let unwrapped = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    };
    match unwrapped {
        IpAddr::V4(v4) => is_ipv4_private(v4),
        IpAddr::V6(v6) => is_ipv6_unique_local(v6),
    }
}

fn is_blocked_ip(raw_ip: IpAddr, block_loopback: bool, block_private: bool) -> bool {
    if tofu_contracts::net::ip_is_public(raw_ip) {
        return false;
    }
    if tofu_contracts::net::is_loopback_or_mapped(raw_ip) {
        return block_loopback;
    }
    if is_private_or_mapped(raw_ip) {
        return block_private;
    }
    true
}

fn env_truthy(env: &Env, key: &str) -> bool {
    env.get(key).is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

pub fn check_ssrf_target(url: &str, env: &Env) -> Result<ParsedHttpUrl, String> {
    let parsed = parse_http_url(url)?;
    let allow_hosts: HashSet<String> = env
        .get("TOFU_BYO_ALLOW_HOSTS")
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if !allow_hosts.contains(&parsed.host.to_ascii_lowercase()) {
        let addrs: Vec<_> = (parsed.host.as_str(), parsed.port)
            .to_socket_addrs()
            .map_err(|e| e.to_string())?
            .collect();
        if addrs.is_empty() {
            return Err("model endpoint DNS returned no addresses".into());
        }
        let block_loopback = env_truthy(env, "TOFU_BYO_BLOCK_LOOPBACK");
        let block_private = env_truthy(env, "TOFU_BYO_BLOCK_PRIVATE");
        for sock in addrs {
            if is_blocked_ip(sock.ip(), block_loopback, block_private) {
                return Err(format!(
                    "model endpoint resolves to blocked address {}",
                    sock.ip()
                ));
            }
        }
    }
    Ok(parsed)
}

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

fn discovery_tls_config() -> Result<Arc<rustls::ClientConfig>, String> {
    static CONFIG: OnceLock<Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|e| format!("TLS config failed: {e}"))?
                .with_root_certificates(roots)
                .with_no_client_auth();
            Ok(Arc::new(config))
        })
        .clone()
}

fn decode_chunked_body(mut body: &[u8], limit: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let line_end = body
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| "malformed chunked response".to_owned())?;
        let size_text = String::from_utf8_lossy(&body[..line_end]);
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| "malformed chunk size".to_owned())?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if out.len().saturating_add(size) > limit {
            return Err("model discovery response exceeded 4 MiB".into());
        }
        if body.len() < size {
            return Err("truncated chunked response".into());
        }
        out.extend_from_slice(&body[..size]);
        body = body.get(size + 2..).unwrap_or(&[]);
    }
}

fn http_get_models(
    parsed: &ParsedHttpUrl,
    api_key: &str,
    timeout_secs: u64,
) -> Result<(u16, Vec<u8>), String> {
    if api_key.contains(['\r', '\n']) {
        return Err("API key contains invalid HTTP header characters".into());
    }
    let duration = Duration::from_secs(timeout_secs.clamp(1, 60));
    let addrs: Vec<_> = (parsed.host.as_str(), parsed.port)
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .collect();
    if addrs.is_empty() {
        return Err("DNS returned no addresses".to_owned());
    }
    let mut last_connect_err: Option<String> = None;
    let mut tcp_opt: Option<TcpStream> = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, duration) {
            Ok(stream) => {
                tcp_opt = Some(stream);
                break;
            }
            Err(err) => last_connect_err = Some(err.to_string()),
        }
    }
    let tcp = tcp_opt.ok_or_else(|| {
        last_connect_err.unwrap_or_else(|| "DNS returned no reachable addresses".to_owned())
    })?;
    let _ = tcp.set_read_timeout(Some(duration));
    let _ = tcp.set_write_timeout(Some(duration));

    let mut stream: Box<dyn ReadWrite> = if parsed.scheme == "https" {
        let server_name = ServerName::try_from(parsed.host.clone())
            .map_err(|err| format!("invalid TLS server name {:?}: {err}", parsed.host))?;
        let conn = rustls::ClientConnection::new(discovery_tls_config()?, server_name)
            .map_err(|e| e.to_string())?;
        Box::new(rustls::StreamOwned::new(conn, tcp))
    } else {
        Box::new(tcp)
    };

    let default_port = if parsed.scheme == "https" { 443 } else { 80 };
    let host_authority = if parsed.host.contains(':') {
        format!("[{}]", parsed.host)
    } else {
        parsed.host.clone()
    };
    let host_hdr = if parsed.port == default_port {
        host_authority
    } else {
        format!("{host_authority}:{}", parsed.port)
    };
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {host_hdr}\r\nAuthorization: Bearer {api_key}\r\nUser-Agent: Tofu-Bootstrap/1.0\r\nAccept: application/json\r\nConnection: close\r\n\r\n",
        parsed.path_and_query
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())?;

    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    let mut parsed_header: Option<(usize, bool, Option<usize>)> = None;
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.len() > MAX_DISCOVERY_BYTES + 65536 {
                    return Err("model discovery response exceeded 4 MiB".into());
                }
                if parsed_header.is_none() {
                    if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&raw[..end]);
                        let mut is_chunked = false;
                        let mut content_len = None;
                        for line in head.lines().skip(1) {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("transfer-encoding")
                                    && v.to_ascii_lowercase().contains("chunked")
                                {
                                    is_chunked = true;
                                } else if k.trim().eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse::<usize>().ok();
                                }
                            }
                        }
                        parsed_header = Some((end, is_chunked, content_len));
                    }
                }
                if let Some((end, is_chunked, content_len)) = parsed_header {
                    let body_slice = &raw[end + 4..];
                    if let Some(expected) = content_len {
                        if !is_chunked && body_slice.len() >= expected {
                            break;
                        }
                    } else if is_chunked
                        && decode_chunked_body(body_slice, MAX_DISCOVERY_BYTES).is_ok()
                    {
                        break;
                    }
                }
            }
            // A TLS peer closing without close_notify still finishes the response.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof && !raw.is_empty() => break,
            Err(e) => return Err(e.to_string()),
        }
    }
    let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err("missing HTTP header terminator".into());
    };
    let head = String::from_utf8_lossy(&raw[..end]);
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| "missing HTTP status code".to_owned())?;
    let chunked = head.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.starts_with("transfer-encoding:") && lower.contains("chunked")
    });
    let mut body = raw[end + 4..].to_vec();
    if chunked {
        body = decode_chunked_body(&body, MAX_DISCOVERY_BYTES)?;
    }
    if body.len() > MAX_DISCOVERY_BYTES {
        return Err("model discovery response exceeded 4 MiB".into());
    }
    Ok((status, body))
}

/// Fetch an authenticated OpenAI-compatible model catalogue with SSRF blocking.
pub fn discover_models(
    base_url: &str,
    api_key: &str,
    templates: &[Value],
    timeout_secs: u64,
    env: &Env,
) -> Vec<Value> {
    if base_url.is_empty() || api_key.is_empty() {
        return Vec::new();
    }
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let parsed = match check_ssrf_target(&url, env) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("[bootstrap] model discovery blocked for {base_url}: {err}");
            return Vec::new();
        }
    };
    let (status, raw) = match http_get_models(&parsed, api_key, timeout_secs) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("[bootstrap] model discovery failed for {base_url}: {err}");
            return Vec::new();
        }
    };
    if status >= 400 || (300..400).contains(&status) {
        return Vec::new();
    }
    parse_discovered_models(base_url, &raw, templates)
}

/// Parse a raw `/models` response body into normalized bootstrap model rows.
pub fn parse_discovered_models(base_url: &str, raw: &[u8], templates: &[Value]) -> Vec<Value> {
    if raw.len() > MAX_DISCOVERY_BYTES {
        eprintln!("[bootstrap] model discovery response exceeded 4 MiB");
        return Vec::new();
    }
    let text = match std::str::from_utf8(raw) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("[bootstrap] invalid model catalogue JSON: {err}");
            return Vec::new();
        }
    };
    let data: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("[bootstrap] invalid model catalogue JSON: {err}");
            return Vec::new();
        }
    };
    let Some(rows) = data.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };

    let norm_base = base_url.trim_end_matches('/');
    let mut metadata: HashMap<String, &Map<String, Value>> = HashMap::new();
    for tpl in templates {
        if tpl
            .get("base_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim_end_matches('/')
            != norm_base
        {
            continue;
        }
        if let Some(models) = tpl.get("models").and_then(Value::as_array) {
            for model in models {
                if let Some(obj) = model.as_object() {
                    if let Some(id) = obj
                        .get("model_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        metadata.entry(id.to_owned()).or_insert(obj);
                    }
                }
            }
        }
    }

    let mut result: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw_model in rows {
        let Some(obj) = raw_model.as_object() else {
            continue;
        };
        let model_id = obj
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if model_id.is_empty()
            || seen.contains(&model_id)
            || model_id.starts_with("system-")
            || model_id.starts_with("ft:")
            || model_id.starts_with("ft-")
        {
            continue;
        }
        seen.insert(model_id.clone());
        let known = metadata.get(&model_id).copied();
        let caps: Vec<String> = known
            .and_then(|k| k.get("capabilities"))
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_else(|| infer_capabilities(&model_id));
        let aliases: Vec<Value> = known
            .and_then(|k| k.get("aliases"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let rpm = known
            .and_then(|k| k.get("rpm"))
            .and_then(Value::as_i64)
            .filter(|&n| n != 0)
            .unwrap_or(30);
        let cost = known
            .and_then(|k| k.get("cost"))
            .and_then(Value::as_f64)
            .filter(|&c| c != 0.0)
            .unwrap_or(0.01);
        let thinking_default = caps.iter().any(|c| c == "thinking");
        result.push(json!({
            "model_id": model_id,
            "aliases": aliases,
            "capabilities": caps,
            "rpm": rpm,
            "cost": cost,
            "thinking_default": thinking_default,
            "catalog_managed": true,
            "catalog_source": "provider",
        }));
    }
    result.sort_by(|a, b| {
        let ak = a
            .get("model_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        let bk = b
            .get("model_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        ak.cmp(&bk)
    });
    result
}

fn atomic_write_json(
    path: &Path,
    value: &Value,
    mode: Option<u32>,
    prefix: &str,
) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("missing parent directory for {}", path.display()))?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!("{prefix}{}-{seq}.tmp", std::process::id()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(m) = mode {
        opts.mode(m);
    }
    #[cfg(not(unix))]
    let _ = mode;
    let write_res = (|| -> io::Result<()> {
        let mut file = opts.open(&tmp)?;
        #[cfg(unix)]
        if let Some(m) = mode {
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(m));
        }
        let body = format!("{}\n", python_pretty(value));
        file.write_all(body.as_bytes())?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err.to_string());
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err.to_string());
    }
    Ok(())
}

/// Stage a secret-free provider draft + default model selection atomically.
pub fn persist_provider(
    data_root: &Path,
    base_url: &str,
    models: &[Value],
    templates: &[Value],
    default_model: &str,
) -> Result<(), String> {
    if models.is_empty() {
        return Ok(());
    }
    let norm = base_url.trim_end_matches('/');
    let template = templates
        .iter()
        .find(|t| {
            t.get("base_url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim_end_matches('/')
                == norm
        })
        .and_then(Value::as_object);

    let config_path = data_root.join("config/server_config.json");
    let _config_lock =
        server_config_lock::acquire(&config_path).map_err(|error| error.to_string())?;
    let (mut config, config_mode): (Map<String, Value>, u32) =
        match crate::companion::open_regular_nofollow(&config_path) {
            Ok(file) => {
                #[cfg(unix)]
                let existing_mode = file
                    .metadata()
                    .map_err(|error| error.to_string())?
                    .permissions()
                    .mode()
                    & 0o777;
                #[cfg(not(unix))]
                let existing_mode = 0o600;
                let raw = crate::companion::read_open_file_bounded(file, MAX_FRAME_BODY_BYTES)
                    .map_err(|error| error.to_string())?;
                let text = String::from_utf8(raw).map_err(|error| error.to_string())?;
                let parsed = serde_json::from_str(&text)
                    .map_err(|error| format!("Invalid server configuration: {error}"))?;
                (parsed, existing_mode)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (Map::new(), 0o600),
            Err(error) => return Err(error.to_string()),
        };

    let pending_path = data_root.join("config/.bootstrap-provider-pending.json");
    let previous_pending: Map<String, Value> =
        crate::companion::read_bounded_file_nofollow(&pending_path, MAX_FRAME_BODY_BYTES)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();

    let rows: Vec<Value> = models
        .iter()
        .filter(|r| {
            r.as_object().is_some_and(|o| {
                o.get("model_id")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
            })
        })
        .cloned()
        .collect();

    let chosen: BTreeSet<String> = rows
        .iter()
        .filter_map(|r| {
            let id = r.get("model_id").and_then(Value::as_str)?;
            let pinned = r.get("catalog_pinned") == Some(&Value::Bool(true));
            if id == default_model || pinned {
                Some(id.to_owned())
            } else {
                None
            }
        })
        .collect();

    let mut room = MAX_STAGED_MODELS.saturating_sub(chosen.len());
    let mut catalog_models: Vec<Value> = Vec::new();
    for row in rows {
        let id = row.get("model_id").and_then(Value::as_str).unwrap_or("");
        if chosen.contains(id) {
            catalog_models.push(row);
        } else if room > 0 {
            catalog_models.push(row);
            room -= 1;
        }
    }

    let mut live_ids: HashSet<String> = catalog_models
        .iter()
        .filter_map(|m| m.get("model_id").and_then(Value::as_str).map(str::to_owned))
        .collect();

    let prev_matches = previous_pending
        .get("base_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim_end_matches('/')
        == norm;
    if prev_matches {
        if let Some(prev_models) = previous_pending.get("models").and_then(Value::as_array) {
            for old_model in prev_models {
                let Some(id) = old_model
                    .get("model_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                if old_model.get("catalog_pinned") == Some(&Value::Bool(true))
                    && !live_ids.contains(id)
                {
                    catalog_models.push(old_model.clone());
                    live_ids.insert(id.to_owned());
                }
            }
        }
    }

    let raw_proto = template
        .and_then(|t| t.get("protocol"))
        .and_then(Value::as_str)
        .unwrap_or("openai")
        .trim()
        .to_ascii_lowercase();
    let protocol = if raw_proto == "responses" || raw_proto == "openai-responses" {
        "openai_responses".to_owned()
    } else if raw_proto.is_empty() {
        "openai".to_owned()
    } else {
        raw_proto
    };

    let name = template
        .and_then(|t| t.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Bootstrap Provider");
    let brand = template
        .and_then(|t| t.get("brand"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("generic");

    let pending = json!({
        "contract_version": "tofu.bootstrap-provider-stage/v1",
        "name": name,
        "brand": brand,
        "base_url": base_url,
        "protocol": protocol,
        "models": catalog_models,
        "credential_env": "LLM_API_KEYS",
        "default_model": default_model,
    });

    if !default_model.is_empty() {
        let presets = config
            .entry("presets".to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(obj) = presets.as_object_mut() {
            obj.insert("opus".into(), Value::String(default_model.to_owned()));
        }
        let models_obj = config
            .entry("models".to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(obj) = models_obj.as_object_mut() {
            obj.insert("LLM_MODEL".into(), Value::String(default_model.to_owned()));
        }
        let defaults_obj = config
            .entry("model_defaults".to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(obj) = defaults_obj.as_object_mut() {
            obj.insert(
                "default_model".into(),
                Value::String(default_model.to_owned()),
            );
        }
    }

    atomic_write_json(
        &config_path,
        &Value::Object(config),
        Some(config_mode),
        ".bootstrap-config-",
    )?;
    atomic_write_json(&pending_path, &pending, Some(0o600), ".bootstrap-provider-")?;
    Ok(())
}

fn read_stdin_json<R: Read>(reader: R) -> io::Result<String> {
    let bytes = crate::bounded_exec::read_bounded_stdin(reader, MAX_FRAME_BODY_BYTES)?;
    String::from_utf8(bytes).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("stdin did not contain valid UTF-8: {err}"),
        )
    })
}

/// CLI entrypoint for `tofu bootstrap providers <subcommand>`.
pub fn run_cli(args: &[String]) -> i32 {
    let Some(sub) = args.first().map(String::as_str) else {
        eprintln!(
            "Usage: tofu bootstrap providers <list|data-root|infer-caps|choose|template-models|discover|persist>"
        );
        return 2;
    };
    let rest = &args[1..];
    match sub {
        "data-root" => {
            let mut project = crate::resolve_project_root(None);
            let mut i = 0;
            while i < rest.len() {
                if rest[i] == "--project" {
                    if let Some(val) = rest.get(i + 1) {
                        project = PathBuf::from(val);
                        i += 2;
                        continue;
                    }
                }
                i += 1;
            }
            let Some(data_root) = cli_data_root(&project, None) else {
                return 1;
            };
            println!("{}", data_root.display());
            0
        }
        "list" => {
            let mut project = crate::resolve_project_root(None);
            let mut data_root_override: Option<PathBuf> = None;
            let mut extra_dirs: Vec<PathBuf> = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--project" => {
                        if let Some(v) = rest.get(i + 1) {
                            project = PathBuf::from(v);
                            i += 2;
                            continue;
                        }
                    }
                    "--data-root" => {
                        if let Some(v) = rest.get(i + 1) {
                            data_root_override = Some(PathBuf::from(v));
                            i += 2;
                            continue;
                        }
                    }
                    "--extra-dir" => {
                        if let Some(v) = rest.get(i + 1) {
                            extra_dirs.push(PathBuf::from(v));
                            i += 2;
                            continue;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            let Some(data_root) = cli_data_root(&project, data_root_override) else {
                return 1;
            };
            let templates = load_provider_templates(&project, &data_root, &extra_dirs);
            println!("{}", Value::Array(templates));
            0
        }
        "infer-caps" => {
            let model_id = rest.first().map(String::as_str).unwrap_or("");
            println!("{}", json!(infer_capabilities(model_id)));
            0
        }
        "choose" | "template-models" | "discover" | "persist" => {
            let stdin_buf = match read_stdin_json(io::stdin()) {
                Ok(text) => text,
                Err(err) => {
                    eprintln!("error reading stdin JSON: {err}");
                    return 1;
                }
            };
            let payload: Value = match serde_json::from_str(&stdin_buf) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("invalid JSON input: {err}");
                    return 2;
                }
            };
            match sub {
                "choose" => {
                    let models = payload
                        .get("models")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let req = payload
                        .get("requested")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    println!("{}", json!(choose_model(&models, req)));
                    0
                }
                "template-models" => {
                    let base_url = payload
                        .get("base_url")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let templates = payload
                        .get("templates")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    println!("{}", Value::Array(template_models(base_url, &templates)));
                    0
                }
                "discover" => {
                    let base_url = payload
                        .get("base_url")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let api_key = payload.get("api_key").and_then(Value::as_str).unwrap_or("");
                    let timeout = payload.get("timeout").and_then(Value::as_u64).unwrap_or(10);
                    let templates = match payload.get("templates").and_then(Value::as_array) {
                        Some(t) => t.clone(),
                        None => {
                            let project = payload
                                .get("project")
                                .and_then(Value::as_str)
                                .map(PathBuf::from)
                                .unwrap_or_else(|| crate::resolve_project_root(None));
                            let Some(data_root) = cli_data_root(&project, None) else {
                                return 1;
                            };
                            load_provider_templates(&project, &data_root, &[])
                        }
                    };
                    let rows = discover_models(
                        base_url,
                        api_key,
                        &templates,
                        timeout,
                        &envpolicy::process_environment(),
                    );
                    println!("{}", Value::Array(rows));
                    0
                }
                "persist" => {
                    let project = payload
                        .get("project")
                        .and_then(Value::as_str)
                        .map(PathBuf::from)
                        .unwrap_or_else(|| crate::resolve_project_root(None));
                    let explicit_data_root = payload
                        .get("data_root")
                        .and_then(Value::as_str)
                        .map(PathBuf::from);
                    let Some(data_root) = cli_data_root(&project, explicit_data_root) else {
                        return 1;
                    };
                    let base_url = payload
                        .get("base_url")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let models = payload
                        .get("models")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let templates = match payload.get("templates").and_then(Value::as_array) {
                        Some(t) => t.clone(),
                        None => load_provider_templates(&project, &data_root, &[]),
                    };
                    let default_model = payload
                        .get("default_model")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    match persist_provider(&data_root, base_url, &models, &templates, default_model)
                    {
                        Ok(()) => 0,
                        Err(err) => {
                            eprintln!("{err}");
                            1
                        }
                    }
                }
                _ => 2,
            }
        }
        other => {
            eprintln!("error: unknown providers subcommand `{other}`");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infers_capabilities_and_chooses_cheap_chat_model() {
        assert_eq!(
            infer_capabilities("text-embedding-3-small"),
            vec!["embedding"]
        );
        assert_eq!(infer_capabilities("gpt-image-1"), vec!["image_gen"]);
        assert_eq!(infer_capabilities("whisper-1"), vec!["transcription"]);
        assert_eq!(
            infer_capabilities("claude-haiku-4-5"),
            vec!["text", "vision", "thinking", "cheap"]
        );

        let models = vec![
            json!({"model_id": "expensive", "capabilities": ["text"]}),
            json!({"model_id": "cheap-one", "capabilities": ["text", "cheap"]}),
            json!({"model_id": "embed", "capabilities": ["embedding"]}),
        ];
        assert_eq!(choose_model(&models, "missing"), "cheap-one");
        assert_eq!(choose_model(&models, "expensive"), "expensive");
    }

    #[test]
    fn blocks_link_local_ssrf_targets() {
        let env = Env::new();
        assert!(is_blocked_ip(
            IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
            false,
            false
        ));
        assert_eq!(
            check_ssrf_target("http://169.254.169.254/v1/models", &env).unwrap_err(),
            "model endpoint resolves to blocked address 169.254.169.254"
        );
        assert_eq!(
            check_ssrf_target("file:///etc/passwd", &env).unwrap_err(),
            "model endpoint must be an http(s) URL with a hostname"
        );
        // Special-use and non-global-unicast ranges stay blocked even when
        // loopback and private toggles are permissive.
        for blocked in [
            "0.1.2.3",
            "192.0.0.1",
            "198.18.0.1",
            "240.0.0.1",
            "2001::1",
            "2001:2::1",
            "2001:10::1",
            "2001:20::1",
            "2001:db8::1",
            "2002:7f00:0001::1",
            "64:ff9b::127.0.0.1",
            "64:ff9b:1::1",
            "fec0::1",
            "100::1",
            "::ffff:0:8.8.8.8",
            "4000::1",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(
                is_blocked_ip(ip, false, false),
                "expected {blocked} to be blocked even with permissive toggles"
            );
        }
        // Preserve block_loopback and block_private toggles (including IPv4-mapped).
        for loopback in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            let ip: IpAddr = loopback.parse().unwrap();
            assert!(
                !is_blocked_ip(ip, false, true),
                "loopback {loopback} allowed"
            );
            assert!(
                is_blocked_ip(ip, true, false),
                "loopback {loopback} blocked"
            );
        }
        for private in ["10.0.0.1", "100.64.0.1", "fc00::1", "::ffff:10.0.0.1"] {
            let ip: IpAddr = private.parse().unwrap();
            assert!(!is_blocked_ip(ip, true, false), "private {private} allowed");
            assert!(is_blocked_ip(ip, false, true), "private {private} blocked");
        }
        assert!(!is_blocked_ip("1.1.1.1".parse().unwrap(), true, true));
        assert!(!is_blocked_ip(
            "2606:4700:4700::1111".parse().unwrap(),
            true,
            true
        ));
    }

    #[test]
    fn persists_secret_free_stage_and_preserves_pinned_rows() {
        let dir =
            std::env::temp_dir().join(format!("tofu-cli-providers-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let models = vec![
            json!({"model_id": "live", "capabilities": ["text"]}),
            json!({"model_id": "private", "capabilities": ["text"], "catalog_pinned": true, "catalog_source": "manual"}),
        ];
        persist_provider(&dir, "https://api.example.test/v1", &models, &[], "live").unwrap();
        let cfg: Value = serde_json::from_str(
            &fs::read_to_string(dir.join("config/server_config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(cfg["presets"]["opus"], json!("live"));
        assert!(cfg.get("providers").is_none());

        persist_provider(
            &dir,
            "https://api.example.test/v1",
            &[json!({"model_id": "new-live", "capabilities": ["text"]})],
            &[],
            "new-live",
        )
        .unwrap();
        let pending: Value = serde_json::from_str(
            &fs::read_to_string(dir.join("config/.bootstrap-provider-pending.json")).unwrap(),
        )
        .unwrap();
        let ids: Vec<&str> = pending["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["model_id"].as_str())
            .collect();
        assert_eq!(ids, vec!["new-live", "private"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn w30_read_stdin_json_rejects_oversized_and_bounds_reads() {
        use std::sync::atomic::AtomicUsize;

        struct CountingReader {
            fill_len: usize,
            pos: usize,
            consumed: Arc<AtomicUsize>,
        }

        impl Read for CountingReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let total = self.fill_len + 2;
                if self.pos >= total {
                    return Ok(0);
                }
                let n = buf.len().min(total - self.pos);
                for (i, slot) in buf[..n].iter_mut().enumerate() {
                    let idx = self.pos + i;
                    *slot = if idx < self.fill_len {
                        b' '
                    } else if idx == self.fill_len {
                        b'{'
                    } else {
                        b'}'
                    };
                }
                self.pos += n;
                self.consumed.fetch_add(n, Ordering::Relaxed);
                Ok(n)
            }
        }

        let limit = tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
        let consumed = Arc::new(AtomicUsize::new(0));
        let reader = CountingReader {
            fill_len: limit + 16_384,
            pos: 0,
            consumed: Arc::clone(&consumed),
        };
        let Err(err) = read_stdin_json(reader) else {
            panic!("expected oversized stdin JSON to be rejected");
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            consumed.load(Ordering::Relaxed) <= limit + 1,
            "consumed {} bytes past limit",
            consumed.load(Ordering::Relaxed)
        );
        let bad_utf8 = read_stdin_json(io::Cursor::new([0xff, 0xfe])).unwrap_err();
        assert_eq!(bad_utf8.kind(), io::ErrorKind::InvalidData);
    }

    #[cfg(unix)]
    #[test]
    fn w30_provider_reads_reject_symlinks_fifos_and_oversized() {
        let dir = tempfile::tempdir().unwrap();
        let data_root = dir.path().join("data");
        let tpl_dir = data_root.join("config/provider_templates");
        fs::create_dir_all(&tpl_dir).unwrap();

        let outside_tpl = dir.path().join("outside.json");
        fs::write(
            &outside_tpl,
            r#"{"key":"evil-symlink","name":"Evil","base_url":"https://evil.example/v1","models":[{"model_id":"m1","capabilities":["text"]}]}"#,
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside_tpl, tpl_dir.join("evil.json")).unwrap();

        let tpl_fifo = tpl_dir.join("pipe.json");
        assert!(std::process::Command::new("mkfifo")
            .arg(&tpl_fifo)
            .status()
            .unwrap()
            .success());
        let base = dir.path().to_path_buf();
        let dr = data_root.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(load_provider_templates(&base, &dr, &[]));
        });
        let templates = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(v) => v,
            Err(_) => {
                let _ = OpenOptions::new().write(true).open(&tpl_fifo);
                let _ = handle.join();
                panic!("load_provider_templates blocked on FIFO");
            }
        };
        handle.join().unwrap();
        assert!(
            !templates
                .iter()
                .any(|t| t.get("key").and_then(Value::as_str) == Some("evil-symlink")),
            "load_provider_templates followed symlinked template"
        );
        fs::remove_file(&tpl_fifo).unwrap();

        let cfg_real = dir.path().join("real_cfg.json");
        fs::write(&cfg_real, "{}").unwrap();
        let cfg_path = data_root.join("config/server_config.json");
        std::os::unix::fs::symlink(&cfg_real, &cfg_path).unwrap();
        let models = vec![json!({"model_id": "live", "capabilities": ["text"]})];
        let err = persist_provider(
            &data_root,
            "https://api.example.test/v1",
            &models,
            &[],
            "live",
        )
        .unwrap_err();
        assert!(err.contains("symlink"), "{err}");
        fs::remove_file(&cfg_path).unwrap();

        fs::File::create(&cfg_path)
            .unwrap()
            .set_len(MAX_FRAME_BODY_BYTES as u64 + 1)
            .unwrap();
        let huge_err = persist_provider(
            &data_root,
            "https://api.example.test/v1",
            &models,
            &[],
            "live",
        )
        .unwrap_err();
        assert!(huge_err.contains("exceeds"), "{huge_err}");
        fs::remove_file(&cfg_path).unwrap();

        let pending_real = dir.path().join("real_pending.json");
        fs::write(
            &pending_real,
            r#"{"base_url":"https://api.example.test/v1","models":[{"model_id":"leaked-pin","capabilities":["text"],"catalog_pinned":true}]}"#,
        )
        .unwrap();
        let pending_path = data_root.join("config/.bootstrap-provider-pending.json");
        std::os::unix::fs::symlink(&pending_real, &pending_path).unwrap();
        persist_provider(
            &data_root,
            "https://api.example.test/v1",
            &models,
            &[],
            "live",
        )
        .unwrap();
        let saved: Value =
            serde_json::from_str(&fs::read_to_string(&pending_path).unwrap()).unwrap();
        assert!(
            !saved["models"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["model_id"] == "leaked-pin"),
            "persist_provider followed symlinked pending file"
        );
    }
}
