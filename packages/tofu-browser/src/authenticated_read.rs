//! Declared same-origin authenticated JSON read recipe validation & JS script
//! (`lib/browser/authenticated_read.py`).

use regex::Regex;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::sync::LazyLock;

use crate::error::BrowserError;
use crate::url_util::{char_len, val_to_str, PyUrlSplit};

static HEADER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9-]{0,63}$").expect("header regex"));
static QUERY_PARAM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9_]{0,63}$").expect("qparam regex"));

pub const READ_JSON_JS: &str = r#"
(async () => {
  if (location.origin !== args.origin) return {ok: false, reason: 'origin_changed'};
  const url = new URL(args.path, args.origin);
  if (url.origin !== location.origin) return {ok: false, reason: 'origin_changed'};
  for (const [name, values] of Object.entries(args.query)) {
    for (const value of values) url.searchParams.append(name, value);
  }
  const headers = {accept: 'application/json'};
  let token = '';
  if (args.tokenStorage) {
    try { token = window[args.tokenStorage].getItem(args.tokenKey) || ''; }
    catch (_) { return {ok: false, reason: 'credential_unavailable'}; }
    if (typeof token !== 'string' || !token || token.length > 16384) return {ok: false, reason: 'login_required'};
    headers[args.tokenHeader] = args.tokenPrefix + token;
  }
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), 10000);
  let reader;
  try {
    const response = await fetch(url.href, {method: 'GET', credentials: 'same-origin',
      redirect: 'error', headers, signal: controller.signal});
    if ([401, 403].includes(response.status)) return {ok: false, status: response.status, reason: 'login_required'};
    if (!response.ok) return {ok: false, status: response.status, reason: 'http_error'};
    if (new URL(response.url).origin !== args.origin) return {ok: false, reason: 'origin_changed'};
    if (!/json/i.test(response.headers.get('content-type') || '')) return {ok: false, reason: 'not_json'};
    reader = response.body?.getReader();
    if (!reader) return {ok: false, reason: 'empty_body'};
    const decoder = new TextDecoder();
    let text = '', bytes = 0;
    while (true) {
      const chunk = await reader.read();
      if (chunk.done) break;
      bytes += chunk.value.byteLength;
      if (bytes > 262144) return {ok: false, reason: 'response_budget'};
      text += decoder.decode(chunk.value, {stream: true});
    }
    let nodes = 0;
    const secretKey = /^(token|session|jwt|api_?key)$|access.?token|refresh.?token|authorization|password|secret|cookie|credential|session.?id/i;
    const clean = (value, depth = 0) => {
      if (++nodes > 4000 || depth > 16) throw new Error('response_budget');
      if (typeof value === 'string') {
        let out = token ? value.split(token).join('[redacted]') : value;
        return out.replace(/Bearer\s+[A-Za-z0-9._~+/=-]+/gi, 'Bearer [redacted]');
      }
      if (Array.isArray(value)) return value.map(item => clean(item, depth + 1));
      if (value && typeof value === 'object') {
        const result = Object.create(null);
        for (const [key, item] of Object.entries(value)) {
          result[clean(key, depth + 1)] = secretKey.test(key) ? '[redacted]' : clean(item, depth + 1);
        }
        return result;
      }
      return value;
    };
    const body = clean(JSON.parse(text + decoder.decode()));
    if (JSON.stringify(body).length > 262144) return {ok: false, reason: 'response_budget'};
    if (location.origin !== args.origin) return {ok: false, reason: 'origin_changed'};
    return {ok: true, status: response.status, body};
  } catch (_) {
    return {ok: false, reason: controller.signal.aborted ? 'timeout' : 'request_failed'};
  } finally {
    clearTimeout(timer);
    if (reader) await reader.cancel().catch(() => {});
    token = '';
    delete headers[args.tokenHeader];
  }
})()
"#;

pub fn validate_authenticated_read(
    origin: &str,
    path: &str,
    query_parameters: &[String],
    token_storage: &str,
    token_key: &str,
    token_header: &str,
    token_prefix: &str,
) -> Result<(), BrowserError> {
    let parsed = PyUrlSplit::parse(origin).map_err(|_| {
        BrowserError::value_error("Authenticated read origin must be an HTTP(S) origin")
    })?;
    if !matches!(parsed.scheme.as_str(), "http" | "https")
        || parsed.netloc.is_empty()
        || parsed.username().is_some()
        || parsed.password().is_some()
        || !parsed.path.is_empty()
        || !parsed.query.is_empty()
        || !parsed.fragment.is_empty()
    {
        return Err(BrowserError::value_error(
            "Authenticated read origin must be an HTTP(S) origin",
        ));
    }
    if !path.starts_with('/')
        || path.starts_with("//")
        || path.chars().any(|c| matches!(c, '?' | '#' | '\\'))
        || path.contains("..")
        || char_len(path) > 1024
    {
        return Err(BrowserError::value_error(
            "Authenticated read path must be a fixed same-origin path",
        ));
    }
    if !matches!(token_storage, "" | "localStorage" | "sessionStorage") {
        return Err(BrowserError::value_error(
            "Unsupported browser credential storage",
        ));
    }
    if !token_storage.is_empty() && (token_key.is_empty() || char_len(token_key) > 128) {
        return Err(BrowserError::value_error(
            "A bounded adapter-declared token key is required",
        ));
    }
    let header_lower = token_header.to_ascii_lowercase();
    if !HEADER_RE.is_match(token_header)
        || matches!(
            header_lower.as_str(),
            "cookie" | "host" | "origin" | "referer"
        )
        || token_prefix.contains('\r')
        || token_prefix.contains('\n')
        || char_len(token_prefix) > 32
    {
        return Err(BrowserError::value_error("Invalid credential header"));
    }
    if query_parameters.len() > 16 || query_parameters.iter().any(|k| !QUERY_PARAM_RE.is_match(k)) {
        return Err(BrowserError::value_error(
            "Query parameter names must be bounded and explicit",
        ));
    }
    Ok(())
}

pub fn normalize_authenticated_query(
    query: &Value,
    allowed_params: &[String],
) -> Result<Value, BrowserError> {
    let Some(map) = query.as_object() else {
        return Err(BrowserError::value_error(
            "Undeclared authenticated request query parameter",
        ));
    };
    let allowed: HashSet<&str> = allowed_params.iter().map(String::as_str).collect();
    for k in map.keys() {
        if !allowed.contains(k.as_str()) {
            return Err(BrowserError::value_error(
                "Undeclared authenticated request query parameter",
            ));
        }
    }
    let mut normalized = Map::new();
    let mut total = 0usize;
    for (k, v) in map {
        let items: Vec<&Value> = match v {
            Value::Array(a) => a.iter().collect(),
            other => vec![other],
        };
        if items.len() > 64
            || items
                .iter()
                .any(|item| !matches!(item, Value::String(_) | Value::Number(_) | Value::Bool(_)))
        {
            return Err(BrowserError::value_error(
                "Query values must be bounded scalar lists",
            ));
        }
        let strs: Vec<Value> = items
            .into_iter()
            .map(|item| {
                let s = val_to_str(Some(item));
                total += char_len(&s);
                Value::String(s)
            })
            .collect();
        normalized.insert(k.clone(), Value::Array(strs));
    }
    if total > 8192 {
        return Err(BrowserError::value_error(
            "Authenticated query exceeds the 8192-character budget",
        ));
    }
    Ok(Value::Object(normalized))
}
