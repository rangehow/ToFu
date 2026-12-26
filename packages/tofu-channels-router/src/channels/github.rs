//! Pure-Rust GitHub channel normalization, client time/rate-limit/link helpers, and account validation/transitions.

use std::sync::OnceLock;

use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use regex::Regex;
use serde_json::{json, Value};
use url::Url;

use crate::channels::contracts::channels_contract;
use crate::channels::model::{session_owns_status, ThreadKey};
use crate::error::RpcError;
use crate::util::{py_int_or_zero, py_str, py_str_or_empty};

static SUBJECT_URL_RE: OnceLock<Regex> = OnceLock::new();
static LINK_HEADER_RE: OnceLock<Regex> = OnceLock::new();

fn subject_url_re() -> &'static Regex {
    SUBJECT_URL_RE.get_or_init(|| {
        Regex::new(r"/(issues|pulls)/([1-9][0-9]{0,9})$").expect("valid subject_url regex")
    })
}

fn link_header_re() -> &'static Regex {
    LINK_HEADER_RE.get_or_init(|| {
        Regex::new(r#"<([^>]+)>\s*;\s*rel="([^"]+)""#).expect("valid Link header regex")
    })
}

fn github_cfg() -> &'static Value {
    &channels_contract()["x-github"]
}

pub fn api_version() -> &'static str {
    github_cfg()["apiVersion"]
        .as_str()
        .expect("GitHub API version")
}

pub fn account_probe_request_timeout_ms() -> u64 {
    github_cfg()["accountProbeRequestTimeoutMs"]
        .as_u64()
        .expect("GitHub account probe timeout")
}

pub fn token_fingerprint(token: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(token.as_bytes()))
}

pub fn is_managed_credential(owner: u64, name: &str) -> bool {
    let base = format!("channel.u{owner}.github.token");
    name == base
        || name
            .strip_prefix(&base)
            .and_then(|suffix| suffix.strip_prefix('.'))
            .is_some_and(|version| {
                version.len() == 24
                    && version
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            })
}

pub fn default_api_base_url() -> &'static str {
    github_cfg()["defaultApiBaseUrl"]
        .as_str()
        .unwrap_or("https://api.github.com")
}

pub fn secondary_rate_limit_wait_ms() -> i64 {
    github_cfg()["secondaryRateLimitWaitS"]
        .as_i64()
        .unwrap_or(60)
        * 1000
}

fn marker_template() -> &'static str {
    github_cfg()["outboxMarker"]
        .as_str()
        .unwrap_or("<!-- tofu-channel-outbox:{item} -->")
}

pub fn kind_opening_post() -> i64 {
    github_cfg()["contentKinds"]["openingPost"]
        .as_i64()
        .unwrap_or(1)
}

pub fn external_id(created_ms: i64, kind: i64, object_id: i64) -> Result<String, RpcError> {
    let secs = created_ms.div_euclid(1000);
    let obj128 = i128::from(object_id);
    if obj128 <= 0 || obj128 >= 10_i128.pow(20) || !(0..10_000_000_000).contains(&secs) {
        return Err(RpcError::channel(
            "invalid_external_id",
            "GitHub object outside the event ID range",
        ));
    }
    Ok(format!("{secs:010}{kind}{object_id:020}"))
}

pub fn marker_suffix(item_id: &str) -> String {
    format!("\n\n{}", marker_template().replace("{item}", item_id))
}

pub fn outbox_marker(body: &str) -> String {
    let tmpl = marker_template();
    let Some((prefix, suffix)) = tmpl.split_once("{item}") else {
        return String::new();
    };
    let mut last = String::new();
    let mut pos = 0;
    while let Some(rel) = body[pos..].find(prefix) {
        let item_start = pos + rel + prefix.len();
        if let Some(candidate) = body.get(item_start..item_start + 34) {
            if candidate.strip_prefix("ob").is_some_and(|suffix| {
                suffix
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            }) && body[item_start + 34..].starts_with(suffix)
            {
                last = candidate.to_string();
                pos = item_start + 34 + suffix.len();
                continue;
            }
        }
        pos = item_start;
    }
    last
}

/// Strip GitHub fenced code blocks (`^[ \t]*(`{3,}|~{3,})[^\n]*\n.*?(?:^[ \t]*\1[ \t]*$|\Z)`).
fn strip_github_fences(body: &str) -> String {
    let bytes = body.as_bytes();
    let mut lines: Vec<(usize, usize, &str)> = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        let start = pos;
        while pos < bytes.len() && bytes[pos] != b'\n' {
            pos += 1;
        }
        let line = &body[start..pos];
        if pos < bytes.len() && bytes[pos] == b'\n' {
            pos += 1;
        }
        lines.push((start, pos, line));
    }

    let mut out = String::with_capacity(body.len());
    let mut i = 0;
    while i < lines.len() {
        let (start, end, line) = lines[i];
        let trimmed_start = line.trim_start_matches([' ', '\t']);
        let fence = trimmed_start.as_bytes().first().and_then(|&b| {
            if b == b'`' || b == b'~' {
                let count = trimmed_start.bytes().take_while(|&x| x == b).count();
                if count >= 3 {
                    Some(&trimmed_start[..count])
                } else {
                    None
                }
            } else {
                None
            }
        });
        if let Some(f) = fence {
            if end > start && body[start..end].ends_with('\n') {
                // Find closing fence or consume to EOF (`|\Z`).
                let mut closed_at = None;
                for (j, &(_, _, cand)) in lines.iter().enumerate().skip(i + 1) {
                    let ctrim = cand.trim_start_matches([' ', '\t']);
                    if let Some(after) = ctrim.strip_prefix(f) {
                        if after.bytes().all(|b| b == b' ' || b == b'\t') {
                            closed_at = Some(j);
                            break;
                        }
                    }
                }
                out.push('\n');
                if let Some(cidx) = closed_at {
                    let (cs, ce, _) = lines[cidx];
                    if ce > cs && body[cs..ce].ends_with('\n') {
                        out.push('\n');
                    }
                    i = cidx + 1;
                    continue;
                } else {
                    // Unclosed fence consumes until EOF.
                    break;
                }
            }
        }
        out.push_str(&body[start..end]);
        i += 1;
    }
    out
}

/// Strip GitHub inline code spans `(`+)(?:(?!\1).)+?\1`.
fn strip_github_inline_code(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(ch) = text[i..].chars().next() {
        if ch == '`' {
            let run_start = i;
            let mut k = 0;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
                k += 1;
            }
            if let Some(first_after) = text[i..].chars().next() {
                let search_from = i + first_after.len_utf8();
                let needle = "`".repeat(k);
                if let Some(rel) = text[search_from..].find(&needle) {
                    out.push(' ');
                    i = search_from + rel + k;
                    continue;
                }
            }
            out.push_str(&text[run_start..i]);
        } else {
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Exact match for Python `(?<![A-Za-z0-9_`@/.-])@([A-Za-z0-9](?:[A-Za-z0-9-]{0,38}))(?![A-Za-z0-9_-]|/[A-Za-z0-9])`.
pub fn mentions(body: &str, login: &str) -> bool {
    if body.is_empty() || login.is_empty() {
        return false;
    }
    let prose = strip_github_inline_code(&strip_github_fences(body));
    let target = login.to_ascii_lowercase();
    let bytes = prose.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            let prev_blocked = i > 0
                && matches!(
                    bytes[i - 1],
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'`' | b'@' | b'/' | b'.' | b'-'
                );
            if !prev_blocked && i + 1 < bytes.len() && bytes[i + 1].is_ascii_alphanumeric() {
                let name_start = i + 1;
                let mut name_end = name_start + 1;
                while name_end < bytes.len()
                    && name_end - name_start < 39
                    && (bytes[name_end].is_ascii_alphanumeric() || bytes[name_end] == b'-')
                {
                    name_end += 1;
                }
                let next_blocked = name_end < bytes.len()
                    && (bytes[name_end].is_ascii_alphanumeric()
                        || bytes[name_end] == b'_'
                        || bytes[name_end] == b'-'
                        || (bytes[name_end] == b'/'
                            && name_end + 1 < bytes.len()
                            && bytes[name_end + 1].is_ascii_alphanumeric()));
                if !next_blocked && prose[name_start..name_end].to_ascii_lowercase() == target {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

pub fn iso_seconds(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    match Utc.timestamp_opt(secs, 0).single() {
        Some(dt) => dt.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        None => String::new(),
    }
}

pub fn parse_time_ms(value: &str) -> Option<i64> {
    if value.is_empty() {
        return None;
    }
    let fixed = if let Some(prefix) = value.strip_suffix('Z') {
        format!("{prefix}+00:00")
    } else {
        value.to_string()
    };
    if let Ok(dt) = DateTime::parse_from_rfc3339(&fixed) {
        return Some(dt.timestamp_millis());
    }
    // Fallback for ISO strings without timezone or with fractional seconds.
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M:%S%:z",
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%:z",
    ] {
        if let Ok(dt) = DateTime::parse_from_str(&fixed, fmt) {
            return Some(dt.timestamp_millis());
        }
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(&fixed, fmt) {
            return Some(Utc.from_utc_datetime(&ndt).timestamp_millis());
        }
    }
    None
}

pub fn http_date_ms(value: &str) -> Option<i64> {
    if value.is_empty() {
        return None;
    }
    DateTime::parse_from_rfc2822(value)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

pub fn parse_link_rel(header: &str, rel: &str) -> String {
    for cap in link_header_re().captures_iter(header) {
        if cap.get(2).map(|m| m.as_str()) == Some(rel) {
            return cap.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
        }
    }
    String::new()
}

pub fn rate_limit_resume_ms(
    status: i64,
    retry_after: &str,
    remaining: &str,
    reset: &str,
    date_ms: Option<i64>,
    message: &str,
    now: i64,
) -> Option<i64> {
    if status != 403 && status != 429 {
        return None;
    }
    if !retry_after.is_empty() && retry_after.chars().all(|c| c.is_ascii_digit()) {
        if let Ok(sec) = retry_after.parse::<i64>() {
            return Some(now.saturating_add(sec.saturating_mul(1000)));
        }
    }
    if remaining == "0" && !reset.is_empty() && reset.chars().all(|c| c.is_ascii_digit()) {
        if let Ok(sec) = reset.parse::<i64>() {
            let base = date_ms.unwrap_or(now);
            return Some(now.saturating_add(sec.saturating_mul(1000).saturating_sub(base).max(0)));
        }
    }
    if status == 429 || message.to_lowercase().contains("rate limit") {
        return Some(now.saturating_add(secondary_rate_limit_wait_ms()));
    }
    None
}

pub fn normalize_api_base_url(value: Option<&Value>) -> Result<String, RpcError> {
    let Some(v) = value.filter(|v| !v.is_null()) else {
        return Ok(default_api_base_url().to_string());
    };
    let text = py_str(v).trim().trim_end_matches('/').to_string();
    let parsed = Url::parse(&text).map_err(|_| {
        RpcError::channel(
            "invalid_update",
            "apiBaseUrl must be an https URL, for example https://github.example.com/api/v3",
        )
    })?;
    if parsed.scheme() != "https"
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(RpcError::channel(
            "invalid_update",
            "apiBaseUrl must be an https URL, for example https://github.example.com/api/v3",
        ));
    }
    Ok(text)
}

pub fn web_base_url(api_base: &str) -> String {
    if api_base == default_api_base_url() {
        return "https://github.com".to_string();
    }
    if let Some(prefix) = api_base.strip_suffix("/api/v3") {
        return prefix.to_string();
    }
    if let Ok(parsed) = Url::parse(api_base) {
        let host = parsed.host_str().unwrap_or("");
        if let Some(port) = parsed.port() {
            return format!("{}://{host}:{port}", parsed.scheme());
        }
        return format!("{}://{host}", parsed.scheme());
    }
    api_base.to_string()
}

/// Normalize and validate a GitHub repository identifier (`<owner>/<repo>`, lowercase).
pub fn normalize_repo_name(raw: &str) -> Result<String, RpcError> {
    let trimmed = raw.trim().to_ascii_lowercase();
    let Some((owner, repo)) = trimmed.split_once('/') else {
        return Err(RpcError::channel(
            "invalid_update",
            "Repository must look like owner/repo",
        ));
    };
    let owner_ok = !owner.is_empty()
        && owner.len() <= 39
        && owner.as_bytes()[0].is_ascii_alphanumeric()
        && owner
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    let repo_ok = !repo.is_empty()
        && repo.len() <= 100
        && repo != "."
        && repo != ".."
        && !repo.contains('/')
        && repo.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        });
    if !owner_ok || !repo_ok {
        return Err(RpcError::channel(
            "invalid_update",
            "Repository must look like owner/repo",
        ));
    }
    Ok(trimmed)
}

/// Validate, normalize, and sort GitHub repository-level default rules (`repoRules`).
pub fn normalize_repo_rules(value: &Value) -> Result<Vec<Value>, RpcError> {
    let Some(items) = value.as_array() else {
        return Err(RpcError::channel(
            "invalid_update",
            "repoRules must be an array of {repo, mode, replyPolicy}",
        ));
    };
    let configurable: Vec<&str> = channels_contract()["$defs"]["ConfigurableThreadMode"]["enum"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let policies: Vec<&str> = channels_contract()["$defs"]["ReplyPolicy"]["enum"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();

    let mut seen = std::collections::HashSet::new();
    let mut normalized: Vec<(String, Value)> = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            return Err(RpcError::channel(
                "invalid_update",
                "Each repository rule must be an object with repo, mode and replyPolicy",
            ));
        };
        for key in obj.keys() {
            if !matches!(key.as_str(), "repo" | "mode" | "replyPolicy") {
                return Err(RpcError::channel(
                    "invalid_update",
                    format!("Unknown field '{key}' in repository rule"),
                ));
            }
        }
        let repo_raw = obj
            .get("repo")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::channel("invalid_update", "Repository rule requires repo"))?;
        let repo = normalize_repo_name(repo_raw)?;
        if !seen.insert(repo.clone()) {
            return Err(RpcError::channel(
                "invalid_update",
                format!("Duplicate repository rule for {repo}"),
            ));
        }
        let mode = obj.get("mode").and_then(Value::as_str).ok_or_else(|| {
            RpcError::channel(
                "invalid_update",
                format!("Repository rule for {repo} requires mode"),
            )
        })?;
        if !configurable.contains(&mode) {
            return Err(RpcError::channel(
                "invalid_update",
                format!("Invalid mode '{mode}' for repository {repo}"),
            ));
        }
        let reply_policy = obj
            .get("replyPolicy")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                RpcError::channel(
                    "invalid_update",
                    format!("Repository rule for {repo} requires replyPolicy"),
                )
            })?;
        if !policies.contains(&reply_policy) {
            return Err(RpcError::channel(
                "invalid_update",
                format!("Invalid replyPolicy '{reply_policy}' for repository {repo}"),
            ));
        }
        normalized.push((
            repo.clone(),
            json!({
                "repo": repo,
                "mode": mode,
                "replyPolicy": reply_policy,
            }),
        ));
    }
    normalized.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(normalized.into_iter().map(|(_, v)| v).collect())
}

/// Read validated repository rules from a stored GitHub account record for views.
pub fn account_repo_rules(account: Option<&Value>) -> Vec<Value> {
    let Some(raw) = account.and_then(|acc| acc.get("repoRules")) else {
        return Vec::new();
    };
    normalize_repo_rules(raw).unwrap_or_default()
}

fn user_pair(val: Option<&Value>) -> (String, String) {
    let Some(obj) = val.and_then(Value::as_object) else {
        return (String::new(), String::new());
    };
    let uid = obj
        .get("id")
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
        .map(|n| n.to_string())
        .unwrap_or_default();
    let login = py_str_or_empty(obj.get("login"));
    (uid, login)
}

fn mentioned_ids(body: &str, identity: &Value) -> Vec<String> {
    let owner = py_str_or_empty(identity.get("uid"));
    let login = py_str_or_empty(identity.get("mis"));
    if !owner.is_empty() && mentions(body, &login) {
        vec![owner]
    } else {
        vec![]
    }
}

pub fn notification_thread(item: &Value) -> Value {
    let Some(obj) = item.as_object() else {
        return Value::Null;
    };
    let subject = obj.get("subject").and_then(Value::as_object);
    let repo = obj.get("repository").and_then(Value::as_object);
    let stype = py_str_or_empty(subject.and_then(|s| s.get("type")));
    let is_pull = match stype.as_str() {
        "Issue" => false,
        "PullRequest" => true,
        _ => return Value::Null,
    };
    let url = py_str_or_empty(subject.and_then(|s| s.get("url")));
    let Some(cap) = subject_url_re().captures(&url) else {
        return Value::Null;
    };
    let full_name = py_str_or_empty(repo.and_then(|r| r.get("full_name")));
    if full_name.is_empty() {
        return Value::Null;
    }
    let num_str = cap.get(2).map(|m| m.as_str()).unwrap_or("");
    let Ok(num) = num_str.parse::<i64>() else {
        return Value::Null;
    };
    let Ok(tk) = ThreadKey::new(
        "github",
        "issue",
        &format!("{}#{num}", full_name.to_lowercase()),
    ) else {
        return Value::Null;
    };
    json!({
        "thread": tk.to_json(),
        "title": py_str_or_empty(subject.and_then(|s| s.get("title"))),
        "is_pull": is_pull,
    })
}

pub fn issue_event(issue: &Value, thread_str: &str, identity: &Value) -> Result<Value, RpcError> {
    let Some(obj) = issue.as_object() else {
        return Ok(Value::Null);
    };
    let Some(oid) = obj
        .get("id")
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
    else {
        return Ok(Value::Null);
    };
    let Some(created_str) = obj.get("created_at").and_then(Value::as_str) else {
        return Ok(Value::Null);
    };
    let Some(created) = parse_time_ms(created_str) else {
        return Ok(Value::Null);
    };
    let tk = ThreadKey::parse(thread_str)?;
    let title = py_str_or_empty(obj.get("title"));
    let body = obj.get("body").and_then(Value::as_str).unwrap_or("");
    let (sender_id, sender_name) = user_pair(obj.get("user"));
    let sender_kind = if py_str_or_empty(obj.get("user").and_then(|u| u.get("type"))) == "Bot" {
        "bot"
    } else {
        "user"
    };
    let kind = kind_opening_post();
    let ext = external_id(created, kind, oid)?;
    let text = format!("{title}\n\n{body}").trim().to_string();
    Ok(json!({
        "thread": tk.to_json(),
        "external_id": ext,
        "sender_id": sender_id,
        "sender_name": sender_name,
        "sender_kind": sender_kind,
        "text": text,
        "sent_at_ms": created,
        "thread_title": title,
        "message_type": kind,
        "mentioned_ids": mentioned_ids(body, identity),
        "outbox_marker": outbox_marker(body),
        "url": py_str_or_empty(obj.get("html_url")),
    }))
}

pub fn comment_event(
    comment: &Value,
    thread_str: &str,
    kind: i64,
    identity: &Value,
    title: &str,
    reply_ext: &str,
    reply_sender: &str,
) -> Result<Value, RpcError> {
    let Some(obj) = comment.as_object() else {
        return Ok(Value::Null);
    };
    let Some(oid) = obj
        .get("id")
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
    else {
        return Ok(Value::Null);
    };
    let Some(created_str) = obj.get("created_at").and_then(Value::as_str) else {
        return Ok(Value::Null);
    };
    let Some(created) = parse_time_ms(created_str) else {
        return Ok(Value::Null);
    };
    let tk = ThreadKey::parse(thread_str)?;
    let body = obj.get("body").and_then(Value::as_str).unwrap_or("");
    let (sender_id, sender_name) = user_pair(obj.get("user"));
    let sender_kind = if py_str_or_empty(obj.get("user").and_then(|u| u.get("type"))) == "Bot" {
        "bot"
    } else {
        "user"
    };
    let ext = external_id(created, kind, oid)?;
    Ok(json!({
        "thread": tk.to_json(),
        "external_id": ext,
        "sender_id": sender_id,
        "sender_name": sender_name,
        "sender_kind": sender_kind,
        "text": body,
        "sent_at_ms": created,
        "thread_title": title,
        "message_type": kind,
        "mentioned_ids": mentioned_ids(body, identity),
        "reply_to_external_id": reply_ext,
        "reply_to_sender_id": reply_sender,
        "outbox_marker": outbox_marker(body),
        "url": py_str_or_empty(obj.get("html_url")),
    }))
}

pub fn quoted_comment(comment: &Value) -> Value {
    let Some(obj) = comment.as_object() else {
        return Value::Null;
    };
    let is_int_id = obj
        .get("id")
        .map(|v| !v.is_boolean() && v.as_i64().is_some())
        .unwrap_or(false);
    if !is_int_id {
        return Value::Null;
    }
    let body = obj.get("body").and_then(Value::as_str).unwrap_or("");
    let (sender_id, sender_name) = user_pair(obj.get("user"));
    let utype = py_str_or_empty(obj.get("user").and_then(|u| u.get("type")));
    let sk = if sender_id.is_empty() {
        ""
    } else if utype == "Bot" {
        "bot"
    } else {
        "user"
    };
    let sent_at = obj
        .get("created_at")
        .and_then(Value::as_str)
        .and_then(parse_time_ms);
    json!({
        "sender_id": sender_id,
        "sender_name": sender_name,
        "sender_kind": sk,
        "sent_at_ms": sent_at,
        "text": body,
        "marker": outbox_marker(body),
    })
}

pub fn comment_reference(comment: &Value, kind: i64) -> Result<(String, String), RpcError> {
    let Some(obj) = comment.as_object() else {
        return Ok((String::new(), String::new()));
    };
    let Some(oid) = obj
        .get("id")
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
    else {
        return Ok((String::new(), String::new()));
    };
    let Some(created) = obj
        .get("created_at")
        .and_then(Value::as_str)
        .and_then(parse_time_ms)
    else {
        return Ok((String::new(), String::new()));
    };
    let ext = external_id(created, kind, oid)?;
    let (uid, _) = user_pair(obj.get("user"));
    Ok((ext, uid))
}

pub fn apply_github_account_update(payload: &Value) -> Result<Value, RpcError> {
    let mut value = payload
        .get("current")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let update = payload
        .get("update")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("update required"))?;
    let api_base = payload
        .get("api_base")
        .and_then(Value::as_str)
        .unwrap_or("");
    let has_cred = payload
        .get("has_credential")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let credential = payload.get("credential").cloned().unwrap_or(Value::Null);
    let probed = payload.get("probed").filter(|v| !v.is_null());
    let moment = py_int_or_zero(payload.get("moment_ms"));

    let cur_val = Value::Object(value.clone());
    let keep_status = session_owns_status(Some(&cur_val));
    if update.contains_key("apiBaseUrl") {
        value.insert(
            "apiBaseUrl".into(),
            if api_base == default_api_base_url() {
                Value::Null
            } else {
                json!(api_base)
            },
        );
    }
    if let Some(raw_rules) = update.get("repoRules") {
        let rules = normalize_repo_rules(raw_rules)?;
        value.insert("repoRules".into(), Value::Array(rules));
    }
    if has_cred {
        value.insert("credential".into(), credential.clone());
    }
    if let Some(p) = probed {
        if let Some(ident) = p.get("identity") {
            value.insert("identity".into(), ident.clone());
        }
        let mut poll = value
            .get("poll")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(interval) = p.get("pollIntervalS").filter(|v| !v.is_null()) {
            poll.insert("intervalS".into(), interval.clone());
        }
        poll.insert("lastAtMs".into(), json!(moment));
        let next_at = poll
            .get("intervalS")
            .and_then(Value::as_i64)
            .filter(|&s| s != 0)
            .map(|s| json!(moment.saturating_add(s.saturating_mul(1000))))
            .unwrap_or(Value::Null);
        poll.insert("nextAtMs".into(), next_at);
        value.insert("poll".into(), Value::Object(poll));
    }

    let enabled = update.get("enabled").and_then(Value::as_bool);
    let make_status = |st: &str| {
        json!({
            "state": st,
            "detail": "",
            "updatedAtMs": moment,
            "connectedAtMs": Value::Null,
        })
    };
    let cur_enabled = value
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if enabled == Some(true) {
        value.insert("enabled".into(), json!(true));
        if value
            .get("frontierAtMs")
            .map(Value::is_null)
            .unwrap_or(true)
        {
            let server_now = probed
                .and_then(|p| p.get("serverNowMs"))
                .and_then(Value::as_i64)
                .filter(|&n| n != 0);
            value.insert("frontierAtMs".into(), json!(server_now.unwrap_or(moment)));
        }
        if !keep_status {
            value.insert("status".into(), make_status("starting"));
        }
    } else if enabled == Some(false) || (has_cred && credential.is_null() && cur_enabled) {
        value.insert("enabled".into(), json!(false));
        value.insert("status".into(), make_status("disabled"));
    } else if probed.is_some() && cur_enabled && !keep_status {
        value.insert("status".into(), make_status("starting"));
    }

    Ok(json!({ "account": Value::Object(value) }))
}

/// Strongly-typed GitHub thread lookback window (`(floor_ms, start_ms)`).
pub fn thread_window(record: &Value, frontier: i64, skew: i64) -> (i64, i64) {
    let decided =
        py_int_or_zero(record.get("sinceMs")).max(py_int_or_zero(record.get("modeChangedAtMs")));
    let floor = if decided != 0 {
        (decided - skew).max(0)
    } else {
        0
    };
    let start = frontier.max(floor);
    (floor, start)
}

/// Strongly-typed GitHub HTTP error status classification for outbox sends.
pub fn send_error_code(status: u16) -> &'static str {
    match status {
        400 | 422 => "invalid_input",
        403 => "forbidden",
        404 | 410 => "unsupported_target",
        _ => "unknown",
    }
}

pub fn dispatch(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "channels.github.external_id" => {
            let created_ms = py_int_or_zero(payload.get("created_ms"));
            let kind = py_int_or_zero(payload.get("kind"));
            let object_id = py_int_or_zero(payload.get("object_id"));
            Ok(json!({ "external_id": external_id(created_ms, kind, object_id)? }))
        }
        "channels.github.marker_suffix" => {
            let item_id = payload.get("item_id").and_then(Value::as_str).unwrap_or("");
            Ok(json!({ "suffix": marker_suffix(item_id) }))
        }
        "channels.github.outbox_marker" => {
            let body = payload.get("body").and_then(Value::as_str).unwrap_or("");
            Ok(json!({ "marker": outbox_marker(body) }))
        }
        "channels.github.mentions" => {
            let body = payload.get("body").and_then(Value::as_str).unwrap_or("");
            let login = payload.get("login").and_then(Value::as_str).unwrap_or("");
            Ok(json!({ "mentioned": mentions(body, login) }))
        }
        "channels.github.notification_thread" => {
            let item = payload.get("item").unwrap_or(&Value::Null);
            Ok(json!({ "result": notification_thread(item) }))
        }
        "channels.github.issue_event" => {
            let issue = payload.get("issue").unwrap_or(&Value::Null);
            let thread = payload.get("thread").and_then(Value::as_str).unwrap_or("");
            let identity = payload.get("identity").unwrap_or(&Value::Null);
            Ok(json!({ "event": issue_event(issue, thread, identity)? }))
        }
        "channels.github.comment_event" => {
            let comment = payload.get("comment").unwrap_or(&Value::Null);
            let thread = payload.get("thread").and_then(Value::as_str).unwrap_or("");
            let kind = py_int_or_zero(payload.get("kind"));
            let identity = payload.get("identity").unwrap_or(&Value::Null);
            let title = payload.get("title").and_then(Value::as_str).unwrap_or("");
            let reply_ext = payload
                .get("reply_to_external_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let reply_sender = payload
                .get("reply_to_sender_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(json!({
                "event": comment_event(comment, thread, kind, identity, title, reply_ext, reply_sender)?
            }))
        }
        "channels.github.quoted_comment" => {
            let comment = payload.get("comment").unwrap_or(&Value::Null);
            Ok(json!({ "quoted": quoted_comment(comment) }))
        }
        "channels.github.comment_reference" => {
            let comment = payload.get("comment").unwrap_or(&Value::Null);
            let kind = py_int_or_zero(payload.get("kind"));
            let (ext, uid) = comment_reference(comment, kind)?;
            Ok(json!({ "external_id": ext, "author_id": uid }))
        }
        "channels.github.iso_seconds" => {
            let ms = py_int_or_zero(payload.get("ms"));
            Ok(json!({ "iso": iso_seconds(ms) }))
        }
        "channels.github.parse_time_ms" => {
            let v = payload.get("value").and_then(Value::as_str).unwrap_or("");
            Ok(json!({ "ms": parse_time_ms(v) }))
        }
        "channels.github.http_date_ms" => {
            let v = payload.get("value").and_then(Value::as_str).unwrap_or("");
            Ok(json!({ "ms": http_date_ms(v) }))
        }
        "channels.github.parse_link_rel" => {
            let header = payload.get("header").and_then(Value::as_str).unwrap_or("");
            let rel = payload.get("rel").and_then(Value::as_str).unwrap_or("");
            Ok(json!({ "url": parse_link_rel(header, rel) }))
        }
        "channels.github.rate_limit_resume_ms" => {
            let status = py_int_or_zero(payload.get("status"));
            let retry_after = payload
                .get("retry_after")
                .and_then(Value::as_str)
                .unwrap_or("");
            let remaining = payload
                .get("remaining")
                .and_then(Value::as_str)
                .unwrap_or("");
            let reset = payload.get("reset").and_then(Value::as_str).unwrap_or("");
            let date_ms = payload.get("date_ms").and_then(Value::as_i64);
            let message = payload.get("message").and_then(Value::as_str).unwrap_or("");
            let now = py_int_or_zero(payload.get("now"));
            Ok(json!({
                "resume_ms": rate_limit_resume_ms(status, retry_after, remaining, reset, date_ms, message, now)
            }))
        }
        "channels.github.normalize_api_base_url" => {
            Ok(json!({ "url": normalize_api_base_url(payload.get("value"))? }))
        }
        "channels.github.web_base_url" => {
            let api = payload
                .get("api_base")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(json!({ "url": web_base_url(api) }))
        }
        "channels.github.apply_account_update" => apply_github_account_update(payload),
        "channels.github.due_work" => {
            let now = py_int_or_zero(payload.get("now"));
            let next_poll = payload.get("next_poll_at").and_then(Value::as_i64);
            let poll_req = payload
                .get("poll_requested")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let outbox_pending = payload
                .get("outbox_pending")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let blocked_until = py_int_or_zero(payload.get("blocked_until"));
            if blocked_until > now {
                return Ok(json!({
                    "run_outbox": false,
                    "run_poll": false,
                    "wait_seconds": (blocked_until - now) as f64 / 1000.0,
                }));
            }
            let poll = match next_poll {
                Some(ts) => now >= ts,
                None => poll_req,
            };
            if poll || outbox_pending {
                return Ok(json!({
                    "run_outbox": outbox_pending,
                    "run_poll": poll,
                    "wait_seconds": 0.0,
                }));
            }
            let wait = next_poll.map(|ts| (ts - now) as f64 / 1000.0);
            Ok(json!({
                "run_outbox": false,
                "run_poll": false,
                "wait_seconds": wait,
            }))
        }
        "channels.github.account_binding" => {
            let acc = payload.get("account").unwrap_or(&Value::Null);
            let uid = py_str_or_empty(acc.pointer("/identity/uid"));
            let cred = py_str_or_empty(acc.pointer("/credential/name"));
            let api = acc
                .get("apiBaseUrl")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| default_api_base_url());
            Ok(json!({ "binding": [uid, cred, api] }))
        }
        "channels.github.thread_window" => {
            let record = payload.get("record").unwrap_or(&Value::Null);
            let frontier = py_int_or_zero(payload.get("frontier"));
            let skew = py_int_or_zero(payload.get("skew"));
            let (floor, start) = thread_window(record, frontier, skew);
            Ok(json!({ "floor": floor, "start": start }))
        }
        "channels.github.send_error_code" => {
            let status = py_int_or_zero(payload.get("status"));
            let code = u16::try_from(status)
                .map(send_error_code)
                .unwrap_or("unknown");
            Ok(json!({ "code": code }))
        }
        _ => Err(RpcError::unknown_op(op)),
    }
}
