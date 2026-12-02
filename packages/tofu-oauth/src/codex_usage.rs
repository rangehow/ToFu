//! Codex earned usage-limit reset credit domain logic, ported from
//! `lib/oauth/codex_usage.py`.

use std::collections::{BTreeSet, HashSet};
use std::sync::OnceLock;

use chrono::DateTime;
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::OAuthError;
use crate::json_util::{bounded_int, bounded_text, py_str_or_empty};
use crate::jwt::namespaced_fingerprint;
use crate::pkce::generate_uuid_v4;

pub const CODEX_USAGE_RESET_TTL_S: i64 = 30 * 60;
pub const CODEX_USAGE_RESET_FAILURE_RETRY_S: i64 = 60;
pub const CODEX_USAGE_QUOTA_FRESH_S: i64 = 60;
pub const CACHE_SCHEMA_VERSION: i64 = 1;
const MAX_AVAILABLE_COUNT: i64 = 100;
const MAX_DETAILS: usize = 16;
const MAX_TITLE_CHARS: usize = 160;
const MAX_DESCRIPTION_CHARS: usize = 400;
const PENDING_REDEEM_TTL_S: i64 = 24 * 60 * 60;
const OBSERVATION_RETENTION_S: i64 = 24 * 60 * 60;
const PENDING_REQUEST_ID_CHARS: usize = 64;
const CONSUME_SUCCESS_CODE: &str = "reset";

fn hex_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]+$").unwrap())
}

fn is_hex24(s: &str) -> bool {
    s.len() == 24 && hex_re().is_match(s)
}

fn timestamp_int(v: Option<&Value>) -> Option<i64> {
    bounded_int(v, 1, None)
}

/// Build the opaque owner/account cache identity (`codex_usage._identity`).
pub fn codex_usage_identity(stored: Option<&Value>, owner_user_id: &str) -> Option<Value> {
    let account_id = stored
        .and_then(Value::as_object)
        .map(|o| py_str_or_empty(o.get("account_id")).trim().to_owned())
        .unwrap_or_default();
    if account_id.is_empty() {
        return None;
    }
    let owner = if owner_user_id.is_empty() {
        "legacy"
    } else {
        owner_user_id
    };
    let account_fp = namespaced_fingerprint("codex-account", &account_id, 24);
    let owner_fp = namespaced_fingerprint("owner", owner, 24);
    let cache_key = namespaced_fingerprint(
        "codex-usage-reset-cache",
        &format!("{owner_fp}:{account_fp}"),
        24,
    );
    Some(json!({
        "cache_key": cache_key,
        "account_fingerprint": account_fp,
        "owner_fingerprint": owner_fp,
    }))
}

/// Validate and normalize one persisted cache entry (`codex_usage._normalise_entry`).
pub fn normalise_usage_entry(raw: &Value) -> Option<Value> {
    let obj = raw.as_object()?;
    let cache_key = py_str_or_empty(obj.get("cache_key"));
    let account_fp = py_str_or_empty(obj.get("account_fingerprint"));
    let owner_fp = py_str_or_empty(obj.get("owner_fingerprint"));
    if !(is_hex24(&cache_key) && is_hex24(&account_fp) && is_hex24(&owner_fp)) {
        return None;
    }
    let state = py_str_or_empty(obj.get("state"));
    if !matches!(state.as_str(), "available" | "none" | "unknown") {
        return None;
    }
    let captured_at = timestamp_int(obj.get("captured_at"))?;
    let available_count: Value = match state.as_str() {
        "available" => {
            let count = bounded_int(obj.get("available_count"), 1, Some(MAX_AVAILABLE_COUNT))?;
            Value::from(count)
        }
        "none" => {
            let count = bounded_int(obj.get("available_count"), 0, Some(MAX_AVAILABLE_COUNT))?;
            if count != 0 {
                return None;
            }
            Value::from(0)
        }
        _ => Value::Null,
    };

    let mut entry = Map::new();
    entry.insert("cache_key".to_owned(), Value::String(cache_key));
    entry.insert("account_fingerprint".to_owned(), Value::String(account_fp));
    entry.insert("owner_fingerprint".to_owned(), Value::String(owner_fp));
    entry.insert("state".to_owned(), Value::String(state));
    entry.insert("available_count".to_owned(), available_count);
    entry.insert("captured_at".to_owned(), Value::from(captured_at));

    for key in [
        "availability_started_at",
        "expires_at",
        "refresh_failed_at",
        "next_retry_at",
    ] {
        if let Some(ts) = timestamp_int(obj.get(key)) {
            entry.insert(key.to_owned(), Value::from(ts));
        }
    }
    let notif = py_str_or_empty(obj.get("notification_key"));
    if is_hex24(&notif) {
        entry.insert("notification_key".to_owned(), Value::String(notif));
    }
    let credit_set = py_str_or_empty(obj.get("credit_set_fingerprint"));
    if is_hex24(&credit_set) {
        entry.insert(
            "credit_set_fingerprint".to_owned(),
            Value::String(credit_set),
        );
    }
    let reason = py_str_or_empty(obj.get("reason"));
    if matches!(reason.as_str(), "not_reported" | "refresh_failed") {
        entry.insert("reason".to_owned(), Value::String(reason));
    }
    let title = bounded_text(obj.get("title"), MAX_TITLE_CHARS);
    if !title.is_empty() {
        entry.insert("title".to_owned(), Value::String(title));
    }
    let description = bounded_text(obj.get("description"), MAX_DESCRIPTION_CHARS);
    if !description.is_empty() {
        entry.insert("description".to_owned(), Value::String(description));
    }
    if let Some(pending) = obj.get("pending_redeem").and_then(Value::as_object) {
        let p_credit = bounded_text(pending.get("credit_id"), 256);
        let p_request = bounded_text(pending.get("redeem_request_id"), PENDING_REQUEST_ID_CHARS);
        let p_created = timestamp_int(pending.get("created_at"));
        if !p_credit.is_empty() && !p_request.is_empty() {
            if let Some(created_at) = p_created {
                entry.insert(
                    "pending_redeem".to_owned(),
                    json!({
                        "credit_id": p_credit,
                        "redeem_request_id": p_request,
                        "created_at": created_at,
                    }),
                );
            }
        }
    }
    Some(Value::Object(entry))
}

/// Validate the full persisted usage reset cache document (`codex_usage._read_entries` pure logic).
pub fn parse_usage_cache_document(
    raw: Option<&Value>,
    strict: bool,
    file_exists: bool,
) -> Result<Map<String, Value>, OAuthError> {
    let Some(doc) = raw.and_then(Value::as_object) else {
        if strict && file_exists {
            return Err(OAuthError::json_store_read(
                "Existing account evidence has an unsupported schema",
            ));
        }
        return Ok(Map::new());
    };
    if doc.get("schema_version").and_then(Value::as_i64) != Some(CACHE_SCHEMA_VERSION) {
        if strict && file_exists {
            return Err(OAuthError::json_store_read(
                "Existing account evidence has an unsupported schema",
            ));
        }
        return Ok(Map::new());
    }
    let Some(rows) = doc.get("entries").and_then(Value::as_array) else {
        if strict {
            return Err(OAuthError::json_store_read(
                "Existing account evidence is missing its row collection",
            ));
        }
        return Ok(Map::new());
    };
    let mut entries = Map::new();
    for row in rows {
        let norm = normalise_usage_entry(row);
        let lost_pending = row
            .as_object()
            .and_then(|o| o.get("pending_redeem"))
            .is_some_and(|p| !p.is_null())
            && norm
                .as_ref()
                .and_then(Value::as_object)
                .is_none_or(|e| !e.contains_key("pending_redeem"));
        if strict && (norm.is_none() || lost_pending) {
            return Err(OAuthError::json_store_read(
                "Existing account evidence contains an invalid identity or pending record",
            ));
        }
        if let Some(e) = norm {
            if let Some(ck) = e.get("cache_key").and_then(Value::as_str) {
                entries.insert(ck.to_owned(), e);
            }
        }
    }
    Ok(entries)
}

pub fn entry_recency(entry: &Map<String, Value>) -> i64 {
    let captured = entry
        .get("captured_at")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let failed = entry
        .get("refresh_failed_at")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    captured.max(failed)
}

pub fn retain_entry(entry: &Map<String, Value>, now: i64) -> bool {
    if entry
        .get("pending_redeem")
        .is_some_and(|v| !v.is_null() && v.as_object().is_none_or(|m| !m.is_empty()))
    {
        return true;
    }
    if entry.get("state").and_then(Value::as_str) == Some("available") {
        let expiry = entry.get("expires_at").and_then(Value::as_i64).unwrap_or(0);
        return expiry == 0 || expiry > now;
    }
    now - entry_recency(entry) <= OBSERVATION_RETENTION_S
}

/// Filter expired entries (when `now` is given) and sort by recency ascending.
pub fn prepare_entries_for_write(entries: &Map<String, Value>, now: Option<i64>) -> Value {
    let mut rows: Vec<(i64, Value)> = entries
        .values()
        .filter_map(|v| {
            let obj = v.as_object()?;
            if let Some(ts) = now {
                if !retain_entry(obj, ts) {
                    return None;
                }
            }
            Some((entry_recency(obj), v.clone()))
        })
        .collect();
    rows.sort_by_key(|(recency, _)| *recency);
    json!({
        "schema_version": CACHE_SCHEMA_VERSION,
        "entries": rows.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
    })
}

/// Extract structured `rate_limit_reset_credits.available_count`.
pub fn parse_usage_available_count(payload: &Value) -> Option<i64> {
    let summary = payload
        .as_object()?
        .get("rate_limit_reset_credits")?
        .as_object()?;
    bounded_int(summary.get("available_count"), 0, Some(MAX_AVAILABLE_COUNT))
}

/// Parse an ISO-8601 timestamp with explicit timezone offset into positive UTC unix seconds.
pub fn parse_iso_timestamp(value: Option<&Value>) -> Option<i64> {
    let text = py_str_or_empty(value);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = if let Some(prefix) = trimmed.strip_suffix('Z') {
        format!("{prefix}+00:00")
    } else if let Some(prefix) = trimmed.strip_suffix('z') {
        format!("{prefix}+00:00")
    } else {
        trimmed.to_owned()
    };
    let parsed = DateTime::parse_from_rfc3339(&normalized)
        .or_else(|_| DateTime::parse_from_str(&normalized, "%Y-%m-%d %H:%M:%S%:z"))
        .or_else(|_| DateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S%.f%:z"))
        .ok()?;
    let ts = parsed.timestamp();
    (ts > 0).then_some(ts)
}

/// Parse and sort available reset-credit detail rows (`codex_usage._parse_credit_details`).
pub fn parse_credit_details(payload: &Value) -> Vec<Value> {
    let Some(credits) = payload
        .as_object()
        .and_then(|o| o.get("credits"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut rows: Vec<(bool, i64, String, Value)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw in credits {
        if rows.len() >= MAX_DETAILS {
            break;
        }
        let Some(obj) = raw.as_object() else {
            continue;
        };
        let credit_id = bounded_text(obj.get("id"), 256);
        if credit_id.is_empty() || seen.contains(&credit_id) {
            continue;
        }
        let status = py_str_or_empty(obj.get("status"))
            .trim()
            .to_ascii_lowercase();
        if status != "available" {
            continue;
        }
        seen.insert(credit_id.clone());
        let mut row = Map::new();
        row.insert("id".to_owned(), Value::String(credit_id.clone()));
        let expires_at = parse_iso_timestamp(obj.get("expires_at"));
        if let Some(exp) = expires_at {
            row.insert("expires_at".to_owned(), Value::from(exp));
        }
        let title = bounded_text(obj.get("title"), MAX_TITLE_CHARS);
        if !title.is_empty() {
            row.insert("title".to_owned(), Value::String(title));
        }
        let description = bounded_text(obj.get("description"), MAX_DESCRIPTION_CHARS);
        if !description.is_empty() {
            row.insert("description".to_owned(), Value::String(description));
        }
        rows.push((
            expires_at.is_none(),
            expires_at.unwrap_or(0),
            credit_id,
            Value::Object(row),
        ));
    }
    rows.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
    rows.into_iter().map(|(_, _, _, r)| r).collect()
}

pub fn credit_set_fingerprint(account_fingerprint: &str, details: &[Value]) -> String {
    let ids: BTreeSet<String> = details
        .iter()
        .filter_map(|row| {
            row.as_object()?
                .get("id")?
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .collect();
    if ids.is_empty() {
        return String::new();
    }
    let joined = ids.into_iter().collect::<Vec<_>>().join("\0");
    namespaced_fingerprint(
        "codex-reset-credit-set",
        &format!("{account_fingerprint}\0{joined}"),
        24,
    )
}

pub fn build_available_entry(
    identity: &Map<String, Value>,
    available_count: i64,
    details: &[Value],
    previous: Option<&Map<String, Value>>,
    now: i64,
) -> Value {
    let account_fp = py_str_or_empty(identity.get("account_fingerprint"));
    let current_credit_set = credit_set_fingerprint(&account_fp, details);
    let prev_available = previous.is_some_and(|p| {
        p.get("state").and_then(Value::as_str) == Some("available")
            && !py_str_or_empty(p.get("notification_key")).is_empty()
    });
    let prev_credit_set = previous
        .map(|p| py_str_or_empty(p.get("credit_set_fingerprint")))
        .unwrap_or_default();

    let reuse_previous = if prev_available {
        if !current_credit_set.is_empty() {
            prev_credit_set.is_empty() || prev_credit_set == current_credit_set
        } else {
            previous
                .and_then(|p| p.get("available_count"))
                .and_then(Value::as_i64)
                == Some(available_count)
        }
    } else {
        false
    };

    let (notification_key, availability_started_at) = if reuse_previous {
        let p = previous.unwrap();
        let nk = py_str_or_empty(p.get("notification_key"));
        let started = p
            .get("availability_started_at")
            .and_then(Value::as_i64)
            .filter(|&v| v > 0)
            .unwrap_or(now);
        (nk, started)
    } else if !current_credit_set.is_empty() {
        (current_credit_set.clone(), now)
    } else {
        (
            namespaced_fingerprint(
                "codex-reset-availability-epoch",
                &format!("{account_fp}:{available_count}:{now}"),
                24,
            ),
            now,
        )
    };

    let mut entry = identity.clone();
    entry.insert("state".to_owned(), Value::String("available".to_owned()));
    entry.insert("available_count".to_owned(), Value::from(available_count));
    entry.insert("captured_at".to_owned(), Value::from(now));
    entry.insert(
        "availability_started_at".to_owned(),
        Value::from(availability_started_at),
    );
    entry.insert(
        "notification_key".to_owned(),
        Value::String(notification_key),
    );
    if !current_credit_set.is_empty() {
        entry.insert(
            "credit_set_fingerprint".to_owned(),
            Value::String(current_credit_set),
        );
    } else if !prev_credit_set.is_empty() && reuse_previous {
        entry.insert(
            "credit_set_fingerprint".to_owned(),
            Value::String(prev_credit_set),
        );
    }
    if let Some(first) = details.first().and_then(Value::as_object) {
        for key in ["title", "description", "expires_at"] {
            if let Some(val) = first.get(key) {
                let truthy = match val {
                    Value::Null => false,
                    Value::Bool(b) => *b,
                    Value::Number(n) => n.as_i64() != Some(0),
                    Value::String(s) => !s.is_empty(),
                    _ => true,
                };
                if truthy {
                    entry.insert(key.to_owned(), val.clone());
                }
            }
        }
    }
    Value::Object(entry)
}

pub fn build_unknown_entry(
    identity: &Map<String, Value>,
    reason: &str,
    now: i64,
    retry_at: i64,
) -> Value {
    let mut entry = identity.clone();
    entry.insert("state".to_owned(), Value::String("unknown".to_owned()));
    entry.insert("available_count".to_owned(), Value::Null);
    entry.insert("captured_at".to_owned(), Value::from(now));
    entry.insert("reason".to_owned(), Value::String(reason.to_owned()));
    entry.insert("next_retry_at".to_owned(), Value::from(retry_at));
    Value::Object(entry)
}

pub fn needs_refresh(entry: Option<&Map<String, Value>>, now: i64) -> bool {
    let Some(obj) = entry else {
        return true;
    };
    let retry_at = obj
        .get("next_retry_at")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if retry_at > now {
        return false;
    }
    if matches!(
        obj.get("reason").and_then(Value::as_str),
        Some("not_reported" | "refresh_failed")
    ) {
        return true;
    }
    if obj
        .get("refresh_failed_at")
        .and_then(Value::as_i64)
        .is_some_and(|v| v > 0)
    {
        return true;
    }
    let captured_at = obj.get("captured_at").and_then(Value::as_i64).unwrap_or(0);
    now - captured_at > CODEX_USAGE_RESET_TTL_S
}

pub fn project_usage_reset(
    entry: Option<&Map<String, Value>>,
    now: i64,
    refreshing: bool,
    missing_reason: &str,
) -> Value {
    let Some(obj) = entry else {
        return json!({
            "state": "unknown",
            "available_count": null,
            "source": "codex_usage_api",
            "captured_at": null,
            "stale": false,
            "refreshing": refreshing,
            "reason": missing_reason,
        });
    };
    let state = py_str_or_empty(obj.get("state"));
    let captured_at = obj.get("captured_at").and_then(Value::as_i64).unwrap_or(0);
    let refresh_failed_at = obj
        .get("refresh_failed_at")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let stale = matches!(state.as_str(), "available" | "none")
        && (now - captured_at > CODEX_USAGE_RESET_TTL_S || refresh_failed_at > captured_at);
    let mut out = Map::new();
    out.insert("state".to_owned(), Value::String(state));
    out.insert(
        "available_count".to_owned(),
        obj.get("available_count").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "source".to_owned(),
        Value::String("codex_usage_api".to_owned()),
    );
    out.insert("captured_at".to_owned(), Value::from(captured_at));
    out.insert(
        "age_seconds".to_owned(),
        Value::from((now - captured_at).max(0)),
    );
    out.insert("stale".to_owned(), Value::Bool(stale));
    out.insert("refreshing".to_owned(), Value::Bool(refreshing));
    for key in [
        "notification_key",
        "title",
        "description",
        "expires_at",
        "reason",
    ] {
        if let Some(val) = obj.get(key) {
            if !val.is_null() && val.as_str() != Some("") {
                out.insert(key.to_owned(), val.clone());
            }
        }
    }
    let retry_at = obj
        .get("next_retry_at")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if retry_at > now {
        out.insert(
            "retry_after_seconds".to_owned(),
            Value::from(retry_at - now),
        );
    }
    Value::Object(out)
}

pub fn select_redeem_request_id(
    entry: Option<&Map<String, Value>>,
    credit_id: &str,
    now: i64,
) -> String {
    if let Some(pending) = entry
        .and_then(|e| e.get("pending_redeem"))
        .and_then(Value::as_object)
    {
        let created = timestamp_int(pending.get("created_at")).unwrap_or(0);
        if pending.get("credit_id").and_then(Value::as_str) == Some(credit_id) {
            if let Some(rid) = pending.get("redeem_request_id").and_then(Value::as_str) {
                let elapsed = now - created;
                if (0..PENDING_REDEEM_TTL_S).contains(&elapsed) {
                    return rid.to_owned();
                }
            }
        }
    }
    generate_uuid_v4()
}

pub fn classify_consume_response(status: i64, payload: Option<&Value>) -> Value {
    let payload_obj = payload.and_then(Value::as_object);
    let code = payload_obj
        .map(|p| py_str_or_empty(p.get("code")))
        .unwrap_or_default();
    if status == 200 && code == CONSUME_SUCCESS_CODE {
        let mut result = Map::new();
        result.insert("ok".to_owned(), Value::Bool(true));
        result.insert("code".to_owned(), Value::String(code));
        if let Some(wr) = bounded_int(
            payload_obj.and_then(|p| p.get("windows_reset")),
            0,
            Some(MAX_AVAILABLE_COUNT),
        ) {
            result.insert("windows_reset".to_owned(), Value::from(wr));
        }
        if let Some(credit_body) = payload_obj
            .and_then(|p| p.get("credit"))
            .and_then(Value::as_object)
        {
            let redeemed_at = bounded_text(credit_body.get("redeemed_at"), 64);
            if !redeemed_at.is_empty() {
                result.insert("redeemed_at".to_owned(), Value::String(redeemed_at));
            }
        }
        return json!({
            "clear_pending": true,
            "result": Value::Object(result),
        });
    }
    if status == 200 && matches!(code.as_str(), "nothing_to_reset" | "already_redeemed") {
        return json!({
            "clear_pending": true,
            "result": {"ok": false, "error": code},
        });
    }
    if (400..500).contains(&status) {
        return json!({
            "clear_pending": true,
            "result": {"ok": false, "error": "upstream_rejected", "status": status},
        });
    }
    json!({
        "clear_pending": false,
        "result": {"ok": false, "error": "unresolved"},
    })
}

pub fn filter_clear_usage_entries(
    entries: &Map<String, Value>,
    account_id: &str,
    owner_user_id: Option<&str>,
    clear_all: bool,
) -> (Map<String, Value>, usize) {
    let trimmed_acct = account_id.trim();
    if trimmed_acct.is_empty() && owner_user_id.is_none() && !clear_all {
        return (entries.clone(), 0);
    }
    let acct_fp = if !trimmed_acct.is_empty() {
        namespaced_fingerprint("codex-account", trimmed_acct, 24)
    } else {
        String::new()
    };
    let owner_fp = match owner_user_id {
        Some(raw) => {
            let owner = if raw.is_empty() { "legacy" } else { raw };
            namespaced_fingerprint("owner", owner, 24)
        }
        None => String::new(),
    };
    let mut kept = Map::new();
    let mut removed = 0usize;
    for (k, v) in entries {
        let obj = v.as_object();
        let acct_match = acct_fp.is_empty()
            || obj
                .and_then(|o| o.get("account_fingerprint"))
                .and_then(Value::as_str)
                == Some(acct_fp.as_str());
        let owner_match = owner_fp.is_empty()
            || obj
                .and_then(|o| o.get("owner_fingerprint"))
                .and_then(Value::as_str)
                == Some(owner_fp.as_str());
        if acct_match && owner_match {
            removed += 1;
        } else {
            kept.insert(k.clone(), v.clone());
        }
    }
    (kept, removed)
}

/// Validate HTTP status, response byte size (<= 1 MiB), and JSON object shape.
pub fn validate_usage_json_response(
    status: i64,
    content_len: i64,
    payload: Option<&Value>,
    label: &str,
) -> Result<Value, OAuthError> {
    if status != 200 {
        return Err(OAuthError::runtime_error(format!(
            "Codex {label} request failed with HTTP {status}"
        )));
    }
    if content_len > 1024 * 1024 {
        return Err(OAuthError::runtime_error(format!(
            "Codex {label} response exceeded 1 MiB"
        )));
    }
    let Some(obj) = payload.and_then(Value::as_object) else {
        return Err(OAuthError::runtime_error(format!(
            "Codex {label} response was not an object"
        )));
    };
    Ok(Value::Object(obj.clone()))
}

/// Build the refreshed usage-reset entry (available, none, not_reported, or failure fallback).
pub fn build_usage_refresh_entry(
    identity: &Map<String, Value>,
    available_count: Option<i64>,
    details: &[Value],
    previous: Option<&Map<String, Value>>,
    failed: bool,
    now: i64,
) -> Value {
    if failed {
        if let Some(prev) = previous {
            if matches!(
                prev.get("state").and_then(Value::as_str),
                Some("available" | "none")
            ) {
                let mut entry = prev.clone();
                entry.insert("refresh_failed_at".to_owned(), Value::from(now));
                entry.insert(
                    "next_retry_at".to_owned(),
                    Value::from(now + CODEX_USAGE_RESET_FAILURE_RETRY_S),
                );
                return Value::Object(entry);
            }
        }
        return build_unknown_entry(
            identity,
            "refresh_failed",
            now,
            now + CODEX_USAGE_RESET_FAILURE_RETRY_S,
        );
    }
    match available_count {
        None => build_unknown_entry(identity, "not_reported", now, now + CODEX_USAGE_RESET_TTL_S),
        Some(0) => {
            let mut entry = identity.clone();
            entry.insert("state".to_owned(), json!("none"));
            entry.insert("available_count".to_owned(), Value::from(0));
            entry.insert("captured_at".to_owned(), Value::from(now));
            Value::Object(entry)
        }
        Some(count) => build_available_entry(identity, count, details, previous, now),
    }
}

/// Merge a newly refreshed entry with any existing `pending_redeem` and build write payload.
pub fn merge_usage_entry_for_write(
    entries: &Map<String, Value>,
    cache_key: &str,
    entry: &Value,
    now: i64,
) -> Value {
    let mut updated_entries = entries.clone();
    let mut entry_obj = entry.as_object().cloned().unwrap_or_default();
    if let Some(pending) = updated_entries
        .get(cache_key)
        .and_then(Value::as_object)
        .and_then(|e| e.get("pending_redeem"))
        .and_then(Value::as_object)
    {
        entry_obj.insert("pending_redeem".to_owned(), Value::Object(pending.clone()));
    }
    let final_entry = Value::Object(entry_obj);
    updated_entries.insert(cache_key.to_owned(), final_entry.clone());
    let payload = prepare_entries_for_write(&updated_entries, Some(now));
    json!({"payload": payload, "entry": final_entry})
}

/// Apply or clear `pending_redeem` for an identity and prepare the cache write document.
pub fn apply_pending_redeem_for_write(
    entries: &Map<String, Value>,
    identity: &Map<String, Value>,
    pending: Option<&Map<String, Value>>,
    now: i64,
) -> Value {
    let cache_key = py_str_or_empty(identity.get("cache_key"));
    let mut updated = entries.clone();
    let mut entry = match updated.get(&cache_key).and_then(Value::as_object) {
        Some(existing) => existing.clone(),
        None => {
            if pending.is_none() {
                return json!({"write": false, "payload": Value::Null});
            }
            let mut synthesized = identity.clone();
            synthesized.insert("state".to_owned(), json!("unknown"));
            synthesized.insert("available_count".to_owned(), Value::Null);
            synthesized.insert(
                "captured_at".to_owned(),
                Value::from((now - CODEX_USAGE_RESET_TTL_S - 1).max(1)),
            );
            synthesized
        }
    };
    match pending {
        None => {
            entry.remove("pending_redeem");
        }
        Some(p) => {
            entry.insert("pending_redeem".to_owned(), Value::Object(p.clone()));
        }
    }
    updated.insert(cache_key, Value::Object(entry));
    let payload = prepare_entries_for_write(&updated, Some(now));
    json!({"write": true, "payload": payload})
}

/// Evaluate `codex_usage_reset_status` refresh triggers & status projection.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_usage_reset_status(
    entry: Option<&Map<String, Value>>,
    refresh_if_stale: bool,
    quota_refresh_due: bool,
    is_refreshing: bool,
    now: i64,
) -> Value {
    let quota_due = quota_refresh_due
        && entry.is_some_and(|e| now - entry_recency(e) >= CODEX_USAGE_QUOTA_FRESH_S);
    let refresh_needed = refresh_if_stale && (needs_refresh(entry, now) || quota_due);
    let mut projected = project_usage_reset(entry, now, is_refreshing, "not_checked");
    if refresh_needed {
        if let Some(obj) = projected.as_object_mut() {
            let currently_refreshing = obj
                .get("refreshing")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !currently_refreshing && !obj.contains_key("retry_after_seconds") {
                obj.insert("retry_after_seconds".to_owned(), Value::from(5));
            }
        }
    }
    json!({
        "quota_due": quota_due,
        "refresh_needed": refresh_needed,
        "projected": projected,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_identity_and_available_entry_lifecycle() {
        let ident = codex_usage_identity(Some(&json!({"account_id": "acct-42"})), "1").unwrap();
        let ident_obj = ident.as_object().unwrap();
        assert_eq!(ident_obj["cache_key"].as_str().unwrap().len(), 24);

        let details = parse_credit_details(&json!({
            "credits": [
                {"id": "c2", "status": "available", "expires_at": "2026-12-10T00:00:00Z", "title": "Later"},
                {"id": "c1", "status": "available", "expires_at": "2026-12-05T00:00:00Z", "title": "Sooner"},
                {"id": "c3", "status": "redeemed", "expires_at": "2026-12-01T00:00:00Z"}
            ]
        }));
        assert_eq!(details.len(), 2);
        assert_eq!(details[0]["id"], "c1");

        let entry = build_available_entry(ident_obj, 2, &details, None, 1_700_000_000);
        assert_eq!(entry["state"], "available");
        assert_eq!(entry["title"], "Sooner");
        let norm = normalise_usage_entry(&entry).unwrap();
        assert_eq!(norm["available_count"], 2);
    }
}
