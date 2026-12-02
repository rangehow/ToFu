//! MCP upstream version checks / launch-arg rewriting (`lib/mcp/updates.py`) and
//! browser session credential matching / renewal helpers (`lib/mcp/browser_credentials.py`).

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashSet};
use std::sync::OnceLock;

use base64::Engine;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::RpcResult;
use crate::mcp::types_and_transport::{is_stdio, py_str, py_truthy};

// ── Version Comparison & PackageRef (lib/mcp/updates.py) ────────────────────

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

fn version_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\d+(?:\.\d+)*)(.*)$").expect("static regex"))
}

fn pre_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[-._]?(dev|alpha|a|beta|b|rc|post)[-._]?(\d*)").expect("static regex")
    })
}

fn from_spec_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(concat!(
            r"^([A-Za-z0-9](?:[A-Za-z0-9._-]*[A-Za-z0-9])?)",
            r"(\[[^\]]*\])?",
            r"[\s\x1c-\x1f]*(==|>=|<=|~=|!=|>|<)?",
            r"[\s\x1c-\x1f]*([^,;\s\x1c-\x1f]+)?$",
        ))
        .expect("static regex")
    })
}

fn py_is_ws(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '\x1c'..='\x1f')
}

fn py_strip(s: &str) -> &str {
    s.trim_matches(py_is_ws)
}

fn unicode_nd_value(ch: char) -> Option<u8> {
    let cp = ch as u32;
    const BASES: &[u32] = &[
        0x0030, 0x0660, 0x06F0, 0x07C0, 0x0966, 0x09E6, 0x0A66, 0x0AE6, 0x0B66, 0x0BE6, 0x0C66,
        0x0CE6, 0x0D66, 0x0DE6, 0x0E50, 0x0ED0, 0x0F20, 0x1040, 0x1090, 0x17E0, 0x1810, 0x1946,
        0x19D0, 0x1A80, 0x1A90, 0x1B50, 0x1BB0, 0x1C40, 0x1C50, 0xA620, 0xA8D0, 0xA900, 0xA9D0,
        0xA9F0, 0xAA50, 0xABF0, 0xFF10, 0x104A0, 0x11066, 0x110F0, 0x11136, 0x111D0, 0x112F0,
        0x11450, 0x114D0, 0x11650, 0x116C0, 0x11730, 0x118E0, 0x11950, 0x11C50, 0x11D50, 0x11DA0,
        0x11F50, 0x16A60, 0x16AC0, 0x16B50, 0x1D7CE, 0x1D7D8, 0x1D7E2, 0x1D7EC, 0x1D7F6, 0x1E140,
        0x1E2F0, 0x1E4F0, 0x1E950, 0x1FBF0,
    ];
    for &b in BASES {
        if cp >= b && cp < b + 10 {
            return Some((cp - b) as u8);
        }
    }
    None
}

fn py_is_digit(ch: char) -> bool {
    unicode_nd_value(ch).is_some()
        || matches!(
            ch,
            '\u{00B2}'
                | '\u{00B3}'
                | '\u{00B9}'
                | '\u{2070}'
                | '\u{2074}'..='\u{2079}'
                | '\u{2080}'..='\u{2089}'
                | '\u{1369}'..='\u{1371}'
                | '\u{19DA}'
                | '\u{2460}'..='\u{2468}'
                | '\u{2474}'..='\u{247C}'
                | '\u{2488}'..='\u{2490}'
                | '\u{24EA}'
                | '\u{24F5}'..='\u{24FD}'
                | '\u{24FF}'
                | '\u{2776}'..='\u{277E}'
                | '\u{2780}'..='\u{2788}'
                | '\u{278A}'..='\u{2792}'
        )
}

fn canonical_int_str(text: &str) -> String {
    let ascii: String = text
        .chars()
        .filter_map(|c| unicode_nd_value(c).map(|d| (b'0' + d) as char))
        .collect();
    let trimmed = ascii.trim_start_matches('0');
    if trimmed.is_empty() {
        "0".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn cmp_dec_str(a: &str, b: &str) -> Ordering {
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

fn parse_version_key(value: &str) -> Option<(Vec<String>, (i64, String))> {
    let text = py_strip(value).trim_start_matches(['v', 'V']);
    if text.is_empty() {
        return None;
    }
    let caps = version_re().captures(text)?;
    let release: Vec<String> = caps[1].split('.').map(canonical_int_str).collect();
    let rest = &caps[2];
    let mut pre = (0i64, "0".to_owned());
    if !rest.is_empty() {
        let pcaps = pre_re().captures(rest)?;
        let rank = match &pcaps[1] {
            "dev" => -4,
            "a" | "alpha" => -3,
            "b" | "beta" => -2,
            "rc" => -1,
            "post" => 1,
            _ => 0,
        };
        let num = if pcaps[2].is_empty() {
            "0".to_owned()
        } else {
            canonical_int_str(&pcaps[2])
        };
        pre = (rank, num);
    }
    Some((release, pre))
}

pub fn compare_versions(a: &str, b: &str) -> Option<i32> {
    let (mut ra, pa) = parse_version_key(a)?;
    let (mut rb, pb) = parse_version_key(b)?;
    let width = ra.len().max(rb.len());
    ra.resize(width, "0".to_owned());
    rb.resize(width, "0".to_owned());
    for (x, y) in ra.iter().zip(rb.iter()) {
        match cmp_dec_str(x, y) {
            Ordering::Less => return Some(-1),
            Ordering::Greater => return Some(1),
            Ordering::Equal => {}
        }
    }
    let ord = pa.0.cmp(&pb.0).then_with(|| cmp_dec_str(&pa.1, &pb.1));
    Some(match ord {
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
    let (pkg, tag) = (&token[..at], &token[at + 1..]);
    if pkg.is_empty() || tag.is_empty() {
        return None;
    }
    let first_digit = tag.chars().next().is_some_and(py_is_digit);
    if NPM_DIST_TAGS.contains(&tag) || !first_digit {
        return Some((pkg.to_owned(), String::new(), false));
    }
    Some((pkg.to_owned(), tag.to_owned(), true))
}

fn parse_pypi_spec(spec: &str) -> Option<(String, String, String, bool)> {
    let text = py_strip(spec);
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
    let caps = from_spec_re().captures(text)?;
    let pkg = caps.get(1).map(|m| m.as_str()).unwrap_or("");
    let extras = caps.get(2).map(|m| m.as_str()).unwrap_or("");
    let op = caps.get(3).map(|m| m.as_str()).unwrap_or("");
    let ver = caps.get(4).map(|m| m.as_str()).unwrap_or("");
    if op == "==" && !ver.is_empty() {
        Some((pkg.to_owned(), extras.to_owned(), ver.to_owned(), true))
    } else {
        Some((pkg.to_owned(), extras.to_owned(), String::new(), false))
    }
}

fn first_positional(args: &[String], value_flags: &[&str]) -> Option<usize> {
    let mut skip = false;
    for (idx, tok) in args.iter().enumerate() {
        if skip {
            skip = false;
            continue;
        }
        if tok == "--" {
            continue;
        }
        if value_flags.contains(&tok.as_str()) {
            skip = true;
            continue;
        }
        if tok.starts_with('-') {
            continue;
        }
        return Some(idx);
    }
    None
}

fn config_args(cfg: &Value) -> Vec<String> {
    match cfg.get("args") {
        Some(Value::Array(a)) => a.iter().map(py_str).collect(),
        Some(Value::String(s)) => s.chars().map(|c| c.to_string()).collect(),
        _ => Vec::new(),
    }
}

pub fn op_compare_versions(payload: &Value) -> RpcResult<Value> {
    let a = payload.get("a").and_then(Value::as_str).unwrap_or("");
    let b = payload.get("b").and_then(Value::as_str).unwrap_or("");
    Ok(match compare_versions(a, b) {
        Some(v) => json!(v),
        None => Value::Null,
    })
}

pub fn op_parse_version_valid(payload: &Value) -> RpcResult<Value> {
    let v = payload.get("value").and_then(Value::as_str).unwrap_or("");
    Ok(match parse_version_key(v) {
        Some((rel, (rank, num))) => json!([rel, [rank, num]]),
        None => Value::Null,
    })
}

pub fn op_parse_package_ref(payload: &Value) -> RpcResult<Value> {
    let cfg = payload.get("cfg").unwrap_or(&Value::Null);
    if !is_stdio(cfg) {
        return Ok(json!({"ref": Value::Null, "reason": "remote-transport"}));
    }
    let cmd_raw = cfg
        .get("command")
        .filter(|v| py_truthy(Some(v)))
        .map(py_str)
        .unwrap_or_default();
    let command = cmd_raw.rsplit('/').next().unwrap_or("");
    let args = config_args(cfg);
    match command {
        "npx" => {
            let Some(idx) = first_positional(&args, NPX_VALUE_FLAGS) else {
                return Ok(json!({"ref": Value::Null, "reason": "no-package"}));
            };
            let Some((pkg, cur, pinned)) = parse_npm_token(&args[idx]) else {
                return Ok(json!({"ref": Value::Null, "reason": "no-package"}));
            };
            Ok(json!({
                "ref": {
                    "source": "npm",
                    "package": pkg,
                    "extras": "",
                    "current": cur,
                    "pinned": pinned,
                    "arg_index": idx,
                },
                "reason": "",
            }))
        }
        "uvx" => {
            let (idx, parsed) = if let Some(from_at) = args.iter().position(|a| a == "--from") {
                if from_at + 1 >= args.len() {
                    return Ok(json!({"ref": Value::Null, "reason": "no-package"}));
                }
                (from_at + 1, parse_pypi_spec(&args[from_at + 1]))
            } else {
                let Some(idx) = first_positional(&args, UVX_VALUE_FLAGS) else {
                    return Ok(json!({"ref": Value::Null, "reason": "no-package"}));
                };
                let tok = args[idx].strip_suffix("@latest").unwrap_or(&args[idx]);
                (idx, parse_pypi_spec(tok))
            };
            let Some((pkg, extras, cur, pinned)) = parsed else {
                return Ok(json!({"ref": Value::Null, "reason": "local-path"}));
            };
            Ok(json!({
                "ref": {
                    "source": "pypi",
                    "package": pkg,
                    "extras": extras,
                    "current": cur,
                    "pinned": pinned,
                    "arg_index": idx,
                },
                "reason": "",
            }))
        }
        _ => Ok(json!({"ref": Value::Null, "reason": "unsupported-launcher"})),
    }
}

pub fn op_build_updated_args(payload: &Value) -> RpcResult<Value> {
    let cfg = payload.get("cfg").unwrap_or(&Value::Null);
    let r = payload.get("ref").unwrap_or(&Value::Null);
    let latest = payload.get("latest").and_then(Value::as_str).unwrap_or("");
    let mut args = config_args(cfg);
    let source = r.get("source").and_then(Value::as_str).unwrap_or("");
    let pkg = r.get("package").and_then(Value::as_str).unwrap_or("");
    let extras = r.get("extras").and_then(Value::as_str).unwrap_or("");
    let arg_index = r.get("arg_index").and_then(Value::as_u64).unwrap_or(0) as usize;
    if arg_index < args.len() {
        if source == "npm" {
            args[arg_index] = format!("{pkg}@{latest}");
        } else {
            args[arg_index] = format!("{pkg}{extras}=={latest}");
            while let Some(at) = args.iter().position(|a| a == "--exclude-newer") {
                let end = (at + 2).min(args.len());
                args.drain(at..end);
            }
        }
    }
    Ok(json!(args))
}

pub fn op_eval_server_update(payload: &Value) -> RpcResult<Value> {
    let r = payload.get("ref").unwrap_or(&Value::Null);
    let latest = payload.get("latest").and_then(Value::as_str).unwrap_or("");
    let live_version = payload
        .get("live_version")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut current = r
        .get("current")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if current.is_empty() && !live_version.is_empty() && parse_version_key(live_version).is_some() {
        current = live_version
            .trim()
            .trim_start_matches(['v', 'V'])
            .to_owned();
    }
    let update_available: Value = if !latest.is_empty() && !current.is_empty() {
        let newer = compare_versions(latest, &current);
        Value::Bool(newer.is_some_and(|n| n > 0))
    } else {
        Value::Null
    };
    Ok(json!({
        "updatable": true,
        "source": r.get("source").cloned().unwrap_or(json!("")),
        "package": r.get("package").cloned().unwrap_or(json!("")),
        "pinned": r.get("pinned").cloned().unwrap_or(json!(false)),
        "current": current,
        "latest": latest,
        "update_available": update_available,
        "error": if latest.is_empty() { "lookup-failed" } else { "" },
    }))
}

// ── Browser Credentials (lib/mcp/browser_credentials.py) ────────────────────

const MAX_COOKIE_BYTES: usize = 4096;
const MIN_SESSION_ENTROPY_BITS: f64 = 64.0;

fn cookie_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$").expect("static regex"))
}

fn is_cookie_name(s: &str) -> bool {
    cookie_name_re().is_match(s)
}

fn is_cookie_octet(ch: char) -> bool {
    ('\u{21}'..'\u{7f}').contains(&ch) && !matches!(ch, '"' | ',' | ';' | '\\')
}

fn fingerprint(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

fn entropy_bits(value: &str) -> f64 {
    let mut alphabet = 0u32;
    if value.chars().any(|c| c.is_ascii_digit()) {
        alphabet += 10;
    }
    if value.chars().any(|c| c.is_ascii_lowercase()) {
        alphabet += 26;
    }
    if value.chars().any(|c| c.is_ascii_uppercase()) {
        alphabet += 26;
    }
    if value.chars().any(|c| !c.is_ascii_alphanumeric()) {
        alphabet += 32;
    }
    if alphabet > 1 {
        value.chars().count() as f64 * f64::from(alphabet).log2()
    } else {
        0.0
    }
}

fn session_like(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_COOKIE_BYTES
        && value.chars().all(is_cookie_octet)
        && !value.contains("://")
        && !value.starts_with(['/', '~'])
        && entropy_bits(value) >= MIN_SESSION_ENTROPY_BITS
}

fn header_pairs(value: &str) -> Vec<(String, String)> {
    if !value.contains('=') {
        return Vec::new();
    }
    let mut pairs = Vec::new();
    for part in value.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((name, cv)) = part.split_once('=') else {
            return Vec::new();
        };
        let name = name.trim();
        if !is_cookie_name(name) {
            return Vec::new();
        }
        pairs.push((name.to_owned(), cv.trim().to_owned()));
    }
    pairs
}

fn usable(val: Option<&Value>) -> bool {
    match val {
        Some(Value::String(s)) => {
            !s.is_empty() && s.len() <= MAX_COOKIE_BYTES && !s.contains(['\0', '\r', '\n'])
        }
        _ => false,
    }
}

fn url_scheme_host(url: &str) -> (String, Option<String>) {
    let cleaned: String = url
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let mut rest = cleaned.as_str();
    let mut scheme = String::new();
    if let Some(i) = rest.find(':') {
        let head = &rest[..i];
        if i > 0
            && head.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            && head
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        {
            scheme = head.to_ascii_lowercase();
            rest = &rest[i + 1..];
        }
    }
    let Some(after) = rest.strip_prefix("//") else {
        return (scheme, None);
    };
    let netloc = after.split(['/', '?', '#']).next().unwrap_or_default();
    let hostinfo = netloc.rsplit('@').next().unwrap_or_default();
    let hostname = match hostinfo.split_once('[') {
        Some((_, b)) => b.split(']').next().unwrap_or_default(),
        None => hostinfo.split(':').next().unwrap_or_default(),
    };
    if hostname.is_empty() {
        return (scheme, None);
    }
    let (h, z) = match hostname.split_once('%') {
        Some((h, z)) => (h.to_lowercase(), format!("%{z}")),
        None => (hostname.to_lowercase(), String::new()),
    };
    (scheme, Some(h + &z))
}

fn host_of(url: &str) -> String {
    url_scheme_host(url).1.unwrap_or_default().to_lowercase()
}

fn same_site(left: &str, right: &str) -> bool {
    let l = left.trim_start_matches('.').to_lowercase();
    let r = right.trim_start_matches('.').to_lowercase();
    !l.is_empty()
        && !r.is_empty()
        && (l == r || l.ends_with(&format!(".{r}")) || r.ends_with(&format!(".{l}")))
}

fn normalized_binding(entry: &Value) -> Option<Value> {
    let url = entry
        .get("url")
        .filter(|v| py_truthy(Some(v)))
        .map(py_str)
        .unwrap_or_default();
    let url = url.trim().to_owned();
    let (scheme, hostname) = url_scheme_host(&url);
    if !matches!(scheme.as_str(), "http" | "https") || hostname.is_none() {
        return None;
    }
    let kind = entry.get("kind").cloned().unwrap_or(Value::Null);
    let mut binding = Map::new();
    binding.insert("kind".to_owned(), kind.clone());
    binding.insert("url".to_owned(), Value::String(url));
    match kind.as_str() {
        Some("cookie") => {
            let name = entry
                .get("name")
                .filter(|v| py_truthy(Some(v)))
                .map(py_str)
                .unwrap_or_default();
            if !is_cookie_name(&name) {
                return None;
            }
            binding.insert("name".to_owned(), entry["name"].clone());
        }
        Some("cookie_header") => {
            let names: Vec<Value> = entry
                .get("names")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter(|n| n.as_str().is_some_and(is_cookie_name))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            let required: Vec<Value> = entry
                .get("required")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter(|n| names.contains(n)).cloned().collect())
                .unwrap_or_default();
            if required.is_empty() {
                return None;
            }
            binding.insert("names".to_owned(), Value::Array(names));
            binding.insert("required".to_owned(), Value::Array(required));
        }
        _ => return None,
    }
    if let Some(Value::String(cid)) = entry.get("client_id") {
        if !cid.is_empty() {
            binding.insert("client_id".to_owned(), Value::String(cid.clone()));
        }
    }
    Some(Value::Object(binding))
}

fn declared_bindings(entry: Option<&Value>, row: &Value) -> Map<String, Value> {
    let env = row.get("env").and_then(Value::as_object);
    let mut out = Map::new();
    let specs = entry
        .and_then(|e| e.get("env_specs"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for spec in specs {
        let Some(cookie) = spec.get("browser_cookie").filter(|c| py_truthy(Some(c))) else {
            continue;
        };
        let configured = cookie
            .get("url_env")
            .filter(|u| py_truthy(Some(u)))
            .and_then(|ue| env.and_then(|e| e.get(&py_str(ue))))
            .filter(|v| py_truthy(Some(v)));
        let url = configured
            .or_else(|| cookie.get("url"))
            .map(py_str)
            .unwrap_or_default();
        let cand = json!({
            "kind": "cookie",
            "name": cookie.get("name").cloned().unwrap_or(Value::Null),
            "url": url.trim(),
        });
        if let Some(b) = normalized_binding(&cand) {
            let key = spec.get("key").map(py_str).unwrap_or_default();
            out.insert(key, b);
        }
    }
    out
}

/// Pure-Rust RFC 2104 HMAC-SHA-256 hex digest.
pub fn hmac_sha256_hex(key: &[u8], message: &[u8]) -> String {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    hex::encode(outer.finalize())
}

#[derive(Clone, PartialEq, Eq)]
struct CookieInfo {
    name: String,
    domain: String,
    path: String,
    host_only: bool,
    http_only: bool,
}

fn path_match(req: &str, cookie: &str) -> bool {
    req == cookie
        || (req.starts_with(cookie)
            && (cookie.ends_with('/') || req[cookie.len()..].starts_with('/')))
}

fn sending_url(cookies: &[CookieInfo]) -> Option<String> {
    let host = cookies
        .iter()
        .map(|c| c.domain.trim_start_matches('.'))
        .max_by_key(|s| s.chars().count())
        .unwrap_or("");
    let path = cookies
        .iter()
        .map(|c| c.path.as_str())
        .max_by_key(|s| s.chars().count())
        .unwrap_or("");
    for c in cookies {
        let dom = c.domain.trim_start_matches('.');
        if c.host_only && host != dom {
            return None;
        }
        if !(host == dom || host.ends_with(&format!(".{dom}"))) {
            return None;
        }
        if !path_match(path, &c.path) {
            return None;
        }
    }
    Some(format!(
        "https://{host}{}",
        if path.starts_with('/') { path } else { "/" }
    ))
}

fn dedup_preserve(items: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

pub fn op_browser_fingerprint(payload: &Value) -> RpcResult<Value> {
    let val = payload.get("value").and_then(Value::as_str).unwrap_or("");
    Ok(Value::String(fingerprint(val)))
}

pub fn op_browser_session_like(payload: &Value) -> RpcResult<Value> {
    let val = payload.get("value").and_then(Value::as_str).unwrap_or("");
    Ok(Value::Bool(session_like(val)))
}

pub fn op_browser_header_pairs(payload: &Value) -> RpcResult<Value> {
    let val = payload.get("value").and_then(Value::as_str).unwrap_or("");
    let pairs: Vec<Value> = header_pairs(val)
        .into_iter()
        .map(|(k, v)| json!([k, v]))
        .collect();
    Ok(Value::Array(pairs))
}

pub fn op_browser_usable(payload: &Value) -> RpcResult<Value> {
    Ok(Value::Bool(usable(payload.get("value"))))
}

pub fn op_browser_host(payload: &Value) -> RpcResult<Value> {
    let url = payload.get("url").and_then(Value::as_str).unwrap_or("");
    Ok(Value::String(host_of(url)))
}

pub fn op_browser_same_site(payload: &Value) -> RpcResult<Value> {
    let left = payload.get("left").and_then(Value::as_str).unwrap_or("");
    let right = payload.get("right").and_then(Value::as_str).unwrap_or("");
    Ok(Value::Bool(same_site(left, right)))
}

pub fn op_browser_normalized(payload: &Value) -> RpcResult<Value> {
    let entry = payload.get("entry").unwrap_or(&Value::Null);
    Ok(normalized_binding(entry).unwrap_or(Value::Null))
}

pub fn op_browser_bindings_for(payload: &Value) -> RpcResult<Value> {
    let entry = payload.get("entry").filter(|v| !v.is_null());
    let row = payload.get("row").unwrap_or(&Value::Null);
    let values = payload
        .get("values")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let stored: Map<String, Value> = row
        .get("browser_credentials")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter(|(_, v)| v.is_object())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default();

    let mut bindings = Map::new();
    for (k, se) in &stored {
        if let Some(Value::String(v)) = values.get(k) {
            if se.get("fingerprint").and_then(Value::as_str) == Some(fingerprint(v).as_str()) {
                if let Some(b) = normalized_binding(se) {
                    bindings.insert(k.clone(), b);
                }
            }
        }
    }
    for (k, mut b) in declared_bindings(entry, row) {
        if let Some(dev) = stored
            .get(&k)
            .and_then(|e| e.get("client_id"))
            .filter(|d| py_truthy(Some(d)))
        {
            if let Some(bobj) = b.as_object_mut() {
                bobj.insert("client_id".to_owned(), dev.clone());
            }
        }
        bindings.insert(k, b);
    }
    Ok(Value::Object(bindings))
}

pub fn op_browser_learning_candidates(payload: &Value) -> RpcResult<Value> {
    let bound: HashSet<String> = payload
        .get("bound")
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    let entry = payload.get("entry").filter(|v| !v.is_null());
    let non_secret: HashSet<String> = entry
        .and_then(|e| e.get("env_specs"))
        .and_then(Value::as_array)
        .map(|specs| {
            specs
                .iter()
                .filter(|s| {
                    s.get("secret") == Some(&Value::Bool(false))
                        || s.get("type").and_then(Value::as_str) == Some("select")
                })
                .filter_map(|s| s.get("key").map(py_str))
                .collect()
        })
        .unwrap_or_default();
    let skip: HashSet<String> = payload
        .get("skip")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let values = payload
        .get("values")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for (k, v) in values {
        let Some(vs) = v.as_str() else {
            continue;
        };
        if bound.contains(&k) || non_secret.contains(&k) || skip.contains(&fingerprint(vs)) {
            continue;
        }
        if session_like(vs) || header_pairs(vs).iter().any(|(_, cv)| session_like(cv)) {
            out.push(json!([k, vs]));
        }
    }
    Ok(Value::Array(out))
}

pub fn op_browser_match_request(payload: &Value) -> RpcResult<Value> {
    let candidates: Vec<(String, String)> = payload
        .get("candidates")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|pair| {
                    let arr = pair.as_array()?;
                    Some((
                        arr.first()?.as_str()?.to_owned(),
                        arr.get(1)?.as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let key_b64 = payload.get("key_b64").and_then(Value::as_str).unwrap_or("");
    let key = base64::engine::general_purpose::STANDARD
        .decode(key_b64)
        .unwrap_or_default();
    let mut entries: Vec<Value> = Vec::new();
    let mut layout: Vec<Value> = Vec::new();
    let mut add = |env_key: &str, idx: Option<usize>, cookie: &str, val: &str| {
        let id = format!("c{}", layout.len());
        layout.push(json!([id, env_key, idx]));
        let mut entry = Map::new();
        entry.insert("id".to_owned(), Value::String(id));
        entry.insert("length".to_owned(), json!(val.encode_utf16().count()));
        entry.insert(
            "mac".to_owned(),
            Value::String(hmac_sha256_hex(&key, val.as_bytes())),
        );
        if !cookie.is_empty() {
            entry.insert("name".to_owned(), Value::String(cookie.to_owned()));
        }
        entries.push(Value::Object(entry));
    };
    for (ek, val) in &candidates {
        if session_like(val) {
            add(ek, None, "", val);
        }
        for (idx, (cn, cv)) in header_pairs(val).iter().enumerate() {
            if !cv.is_empty() {
                add(ek, Some(idx), cn, cv);
            }
        }
    }
    Ok(json!({
        "params": {
            "key": base64::engine::general_purpose::STANDARD.encode(&key),
            "candidates": entries,
        },
        "layout": layout,
    }))
}

pub fn op_browser_bindings_from_matches(payload: &Value) -> RpcResult<Value> {
    let candidates: Vec<(String, String)> = payload
        .get("candidates")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|p| {
                    let arr = p.as_array()?;
                    Some((
                        arr.first()?.as_str()?.to_owned(),
                        arr.get(1)?.as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let layout: Vec<(String, String, Option<usize>)> = payload
        .get("layout")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|row| {
                    let arr = row.as_array()?;
                    Some((
                        arr.first()?.as_str()?.to_owned(),
                        arr.get(1)?.as_str()?.to_owned(),
                        arr.get(2).and_then(Value::as_u64).map(|n| n as usize),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut anchors: Vec<String> = payload
        .get("anchors")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let mut found: Vec<(String, Vec<CookieInfo>)> = Vec::new();
    if let Some(matches) = payload.get("matches").and_then(Value::as_array) {
        for item in matches {
            let Some(iobj) = item.as_object() else {
                continue;
            };
            let Some(id) = iobj.get("id").and_then(Value::as_str) else {
                continue;
            };
            if !layout.iter().any(|(cid, _, _)| cid == id) {
                continue;
            }
            let get_str = |k: &str, def: &str| {
                iobj.get(k)
                    .filter(|v| py_truthy(Some(v)))
                    .map(py_str)
                    .unwrap_or_else(|| def.to_owned())
            };
            let cookie = CookieInfo {
                name: get_str("name", ""),
                domain: get_str("domain", ""),
                path: get_str("path", "/"),
                host_only: py_truthy(iobj.get("hostOnly")),
                http_only: py_truthy(iobj.get("httpOnly")),
            };
            if cookie.name.is_empty() || cookie.domain.is_empty() {
                continue;
            }
            if let Some((_, list)) = found.iter_mut().find(|(cid, _)| cid == id) {
                if !list.contains(&cookie) {
                    list.push(cookie);
                }
            } else {
                found.push((id.to_owned(), vec![cookie]));
            }
        }
    }
    let unique = |cid: &str| {
        found
            .iter()
            .find(|(id, cs)| id == cid && cs.len() == 1)
            .map(|(_, cs)| cs[0].clone())
    };

    let mut learned: Vec<(String, Value)> = Vec::new();
    for (env_key, val) in &candidates {
        let pairs = header_pairs(val);
        let matched: Vec<(usize, CookieInfo)> = layout
            .iter()
            .filter(|(_, k, idx)| k == env_key && idx.is_some())
            .filter_map(|(cid, _, idx)| Some(((*idx)?, unique(cid)?)))
            .collect();
        let required: Vec<String> = matched
            .iter()
            .filter(|(idx, _)| *idx < pairs.len() && session_like(&pairs[*idx].1))
            .map(|(idx, _)| pairs[*idx].0.clone())
            .collect();
        if required.is_empty() {
            continue;
        }
        let cookies: Vec<CookieInfo> = matched.into_iter().map(|(_, c)| c).collect();
        if let Some(url) = sending_url(&cookies) {
            learned.push((
                env_key.clone(),
                json!({
                    "kind": "cookie_header",
                    "url": url,
                    "names": dedup_preserve(pairs.iter().map(|(n, _)| n.clone()).collect()),
                    "required": dedup_preserve(required),
                }),
            ));
        }
    }

    let mut singles: Vec<(String, CookieInfo)> = Vec::new();
    for (cid, key, idx) in &layout {
        if idx.is_some() || learned.iter().any(|(k, _)| k == key) {
            continue;
        }
        if let Some(cookie) = unique(cid) {
            if let Some(slot) = singles.iter_mut().find(|(k, _)| k == key) {
                slot.1 = cookie;
            } else {
                singles.push((key.clone(), cookie));
            }
        }
    }
    anchors.extend(
        learned
            .iter()
            .map(|(_, b)| host_of(b["url"].as_str().unwrap_or(""))),
    );
    anchors.extend(
        singles
            .iter()
            .filter(|(_, c)| c.http_only)
            .map(|(_, c)| c.domain.clone()),
    );
    for (env_key, cookie) in singles {
        if cookie.http_only || anchors.iter().any(|a| same_site(&cookie.domain, a)) {
            let path = if cookie.path.is_empty() {
                "/"
            } else {
                cookie.path.as_str()
            };
            learned.push((
                env_key,
                json!({
                    "kind": "cookie",
                    "name": cookie.name,
                    "url": format!("https://{}{path}", cookie.domain.trim_start_matches('.')),
                }),
            ));
        }
    }
    let mut out = Map::new();
    for (k, v) in learned {
        out.insert(k, v);
    }
    Ok(Value::Object(out))
}

pub fn op_browser_value(payload: &Value) -> RpcResult<Value> {
    let binding = payload.get("binding").unwrap_or(&Value::Null);
    let cookies = payload
        .get("cookies")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if binding.get("kind").and_then(Value::as_str) == Some("cookie") {
        let found = cookies
            .iter()
            .find(|r| r.get("name") == binding.get("name") && usable(r.get("value")))
            .and_then(|r| r.get("value").and_then(Value::as_str))
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null);
        return Ok(found);
    }
    let names = binding
        .get("names")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let required = binding
        .get("required")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut first: Vec<(Value, Value)> = Vec::new();
    for r in cookies {
        let n = r.get("name").cloned().unwrap_or(Value::Null);
        if names.contains(&n) && !first.iter().any(|(x, _)| x == &n) {
            first.push((n, r.get("value").cloned().unwrap_or(Value::Null)));
        }
    }
    let lookup = |n: &Value| first.iter().find(|(x, _)| x == n).map(|(_, v)| v);
    if !required.iter().all(|n| usable(lookup(n))) {
        return Ok(Value::Null);
    }
    let joined = names
        .iter()
        .filter(|n| usable(lookup(n)))
        .map(|n| {
            format!(
                "{}={}",
                py_str(n),
                lookup(n).and_then(Value::as_str).unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    Ok(Value::String(joined))
}

pub fn op_browser_failure_notice(payload: &Value) -> RpcResult<Value> {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let bindings = payload.get("bindings").and_then(Value::as_object);
    let renewed = payload
        .get("renewed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let reason = payload.get("reason").and_then(Value::as_str).unwrap_or("");
    let sites: BTreeSet<String> = bindings
        .map(|m| {
            m.values()
                .filter_map(|b| b.get("url").and_then(Value::as_str))
                .map(host_of)
                .filter(|h| !h.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let joined: Vec<String> = sites.into_iter().collect();
    let site = if joined.is_empty() {
        "its site".to_owned()
    } else {
        joined.join(", ")
    };
    let text = if renewed {
        format!(
            "[Tofu] The {name} MCP server's credential copies the user's browser session on {site}. Tofu replaced the expired copy with the browser's current session and reconnected; repeat the call."
        )
    } else {
        let action = if reason == "no_browser" {
            format!("connect the Tofu browser extension and sign in to {site} there")
        } else {
            format!("sign in to {site} in the browser connected to Tofu")
        };
        format!(
            "[Tofu] The {name} MCP server's credential copies the user's browser session on {site}, and Tofu found no newer session there. Ask the user to {action}; Tofu then copies the session itself. Do not ask the user for cookie values."
        )
    };
    Ok(Value::String(text))
}
