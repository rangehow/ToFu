//! Bounded ClawHub online catalog validation, normalization, manifest checks,
//! GitHub handoff validation, and search/install result assembly.

use crate::error::{StudioError, StudioResult};
use crate::skills::catalog_install::approved_https_url;
use crate::skills::search_policy::{fallback_queries, prefix_only_match};
use crate::skills::zip_safe::unicode_casefold;
use crate::skills::{json_truthy, py_repr_str, py_val_to_str_or_empty};
use crate::util::{char_prefix, opt_str};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashSet};
use std::sync::LazyLock;
use unicode_normalization::UnicodeNormalization;
use url::Url;

const PROVIDER: &str = "clawhub";
const BASE_URL: &str = "https://clawhub.ai";
const ALLOWED_REGISTRY_HOSTS: &[&str] = &["clawhub.ai"];
const ALLOWED_ARCHIVE_HOSTS: &[&str] = &["codeload.github.com"];

const QUERY_MAX_CHARS: usize = 160;
const RESULT_LIMIT_DEFAULT: usize = 5;
const RESULT_LIMIT_MAX: usize = 8;
const RAW_SEARCH_LIMIT: usize = 12;
const MAX_MANIFEST_FILES: usize = 2_000;
const MAX_PACKAGE_BYTES: u64 = 25 * 1024 * 1024;

static OWNER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[a-z0-9][a-z0-9_-]{0,63}\z").expect("valid OWNER_RE"));
static SLUG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[a-z0-9][a-z0-9_-]{0,95}\z").expect("valid SLUG_RE"));
static VERSION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A[0-9A-Za-z][0-9A-Za-z._+-]{0,63}\z").expect("valid VERSION_RE")
});
static REPO_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A[A-Za-z0-9_.-]{1,100}/[A-Za-z0-9_.-]{1,100}\z").expect("valid REPO_RE")
});
static HEX_40_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[0-9a-f]{40}\z").expect("valid HEX_40_RE"));
static HEX_64_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[0-9a-f]{64}\z").expect("valid HEX_64_RE"));

fn online_err(
    msg: impl Into<String>,
    code: impl Into<String>,
    http_status: u16,
    retry_after: Option<i64>,
) -> StudioError {
    let mut e = StudioError::new("OnlineCatalogError", msg)
        .with_code(code)
        .with_extra("http_status", Value::from(http_status));
    if let Some(ra) = retry_after {
        e = e.with_extra("retry_after", Value::from(ra));
    }
    e
}

pub fn clean_text(value: &str, max_chars: usize) -> String {
    let raw: String = value.nfkc().collect();
    let cleaned: String = raw
        .chars()
        .map(|ch| {
            if ch == '\n' || ch == '\t' || (ch as u32) >= 32 {
                ch
            } else {
                ' '
            }
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    char_prefix(&collapsed, max_chars).to_string()
}

fn text_val(val: Option<&Value>, max_chars: usize) -> String {
    let s = val.map(py_val_to_str_or_empty).unwrap_or_default();
    clean_text(&s, max_chars)
}

pub fn normalize_query(value: &str) -> String {
    clean_text(value, QUERY_MAX_CHARS).to_lowercase()
}

pub fn normalize_limit(val: Option<&Value>) -> usize {
    let parsed = match val {
        None | Some(Value::Null) => RESULT_LIMIT_DEFAULT as i64,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(RESULT_LIMIT_DEFAULT as i64),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::String(s)) => char_prefix(s, 16)
            .trim()
            .parse::<i64>()
            .unwrap_or(RESULT_LIMIT_DEFAULT as i64),
        _ => RESULT_LIMIT_DEFAULT as i64,
    };
    parsed.clamp(1, RESULT_LIMIT_MAX as i64) as usize
}

pub fn parse_retry_after(raw: Option<&str>) -> Option<i64> {
    let s = raw?;
    let trimmed = char_prefix(s, 16).trim();
    let val = trimmed.parse::<i64>().ok()?;
    Some(val.clamp(1, 3_600))
}

pub fn build_clawhub_catalog_id(owner: &str, slug: &str) -> StudioResult<String> {
    let norm_owner = owner.trim().to_lowercase();
    let norm_slug = slug.trim().to_lowercase();
    if !OWNER_RE.is_match(&norm_owner) || !SLUG_RE.is_match(&norm_slug) {
        return Err(online_err(
            "ClawHub returned an invalid publisher or skill identifier.",
            "online_invalid_identity",
            502,
            None,
        ));
    }
    let value = format!("clawhub.{norm_owner}.{norm_slug}");
    if value.len() > 128 {
        return Err(online_err(
            "ClawHub skill identifier exceeds the product limit.",
            "online_invalid_identity",
            502,
            None,
        ));
    }
    Ok(value)
}

pub fn parse_clawhub_catalog_id(catalog_id: &str) -> StudioResult<Option<(String, String)>> {
    let value = catalog_id.trim().to_lowercase();
    if !value.starts_with("clawhub.") {
        return Ok(None);
    }
    let parts: Vec<&str> = value.split('.').collect();
    if parts.len() != 3 {
        return Err(online_err(
            "Invalid ClawHub catalog id.",
            "online_invalid_identity",
            400,
            None,
        ));
    }
    let owner = parts[1];
    let slug = parts[2];
    build_clawhub_catalog_id(owner, slug)?;
    Ok(Some((owner.to_string(), slug.to_string())))
}

fn canonical_page_url(val: Option<&Value>) -> String {
    let mut raw = text_val(val, 2_048);
    if raw.starts_with('/') {
        raw = format!("{BASE_URL}{raw}");
    }
    if approved_https_url(&raw, ALLOWED_REGISTRY_HOSTS) {
        raw
    } else {
        String::new()
    }
}

fn first_truthy<'a>(candidates: &[Option<&'a Value>]) -> Option<&'a Value> {
    for v in candidates.iter().flatten() {
        if json_truthy(v) {
            return Some(*v);
        }
    }
    None
}

fn normalize_search_row(row: &Value) -> Option<Value> {
    let obj = row.as_object()?;
    let empty = Map::new();
    let owner_obj = obj
        .get("owner")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let publisher = obj
        .get("publisher")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let native = obj
        .get("native")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let native_skill = native
        .get("skill")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let stats_primary = obj.get("stats").and_then(Value::as_object);
    let stats = match stats_primary {
        Some(m) if !m.is_empty() => m,
        _ => native_skill
            .get("stats")
            .and_then(Value::as_object)
            .unwrap_or(&empty),
    };

    let owner_val = first_truthy(&[
        obj.get("ownerHandle"),
        owner_obj.get("handle"),
        publisher.get("handle"),
        native.get("ownerHandle"),
    ]);
    let owner = text_val(owner_val, 64).to_lowercase();
    let slug = text_val(obj.get("slug"), 96).to_lowercase();
    let catalog_id = build_clawhub_catalog_id(&owner, &slug).ok()?;

    let topics_arr = obj
        .get("topics")
        .and_then(Value::as_array)
        .or_else(|| native_skill.get("topics").and_then(Value::as_array));
    let mut tags: Vec<Value> = Vec::new();
    if let Some(arr) = topics_arr {
        for item in arr.iter().take(12) {
            let t = text_val(Some(item), 64);
            if !t.is_empty() {
                tags.push(Value::String(t));
            }
        }
    }

    let dl_val = first_truthy(&[obj.get("downloads"), stats.get("downloads")]);
    let downloads = match dl_val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => 0,
    }
    .clamp(0, 2_147_483_647);

    let mut version = text_val(obj.get("version"), 64);
    if !version.is_empty() && !VERSION_RE.is_match(&version) {
        version.clear();
    }

    let author_val = first_truthy(&[publisher.get("displayName"), owner_obj.get("displayName")]);
    let author = match author_val {
        Some(v) => text_val(Some(v), 120),
        None => clean_text(&owner, 120),
    };
    let official = obj.get("official").map(json_truthy).unwrap_or(false)
        || publisher.get("official").map(json_truthy).unwrap_or(false);
    let name_val = first_truthy(&[obj.get("displayName"), native_skill.get("displayName")]);
    let name = match name_val {
        Some(v) => text_val(Some(v), 160),
        None => clean_text(&slug, 160),
    };
    let desc_val = first_truthy(&[
        obj.get("summary"),
        obj.get("description"),
        native_skill.get("summary"),
    ]);
    let description = text_val(desc_val, 400);

    let canonical_raw = if let Some(links) = obj.get("links").and_then(Value::as_object) {
        first_truthy(&[obj.get("canonicalUrl"), links.get("canonical")])
    } else {
        obj.get("canonicalUrl")
    };
    let homepage = canonical_page_url(canonical_raw);
    let featured = obj.get("featured").map(json_truthy).unwrap_or(false) || official;

    Some(json!({
        "id": catalog_id,
        "catalog_id": catalog_id,
        "name": name,
        "description": description,
        "tags": tags,
        "author": author,
        "publisher": owner,
        "category": "ClawHub",
        "homepage": homepage,
        "featured": featured,
        "official": official,
        "downloads": downloads,
        "source": PROVIDER,
        "source_revision": version,
        "verified": false,
        "installable": false,
        "unavailable_reason": "Awaiting exact ClawHub verification.",
    }))
}

// ── RPC operations ──────────────────────────────────────────────────────────

pub fn op_query_and_limit(payload: &Value) -> StudioResult<Value> {
    let q = payload
        .get("query")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let norm_q = normalize_query(&q);
    let limit = normalize_limit(payload.get("limit"));
    let online_enabled = payload
        .get("online_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let early = if norm_q.is_empty() {
        json!({
            "catalog": [],
            "online": {
                "provider": PROVIDER,
                "attempted": false,
                "ok": true,
                "cached": false,
                "query": "",
                "verified_count": 0,
            },
        })
    } else if !online_enabled {
        json!({
            "catalog": [],
            "online": {
                "provider": PROVIDER,
                "attempted": false,
                "ok": false,
                "cached": false,
                "query": norm_q,
                "error": "online_discovery_disabled",
                "verified_count": 0,
            },
        })
    } else {
        Value::Null
    };
    Ok(json!({
        "query": norm_q,
        "limit": limit,
        "early": early,
    }))
}

pub fn op_format_install_result(payload: &Value) -> StudioResult<Value> {
    let mut result = payload
        .get("result")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let owner = opt_str(payload, "owner").unwrap_or("");
    let page_url = opt_str(payload, "page_url").unwrap_or("");
    let upstream_revision = opt_str(payload, "upstream_revision").unwrap_or("");
    let upstream_content_hash = opt_str(payload, "upstream_content_hash").unwrap_or("");
    let checked_at = payload
        .get("envelope")
        .and_then(|e| e.get("security"))
        .and_then(|s| s.get("checkedAt"))
        .cloned()
        .unwrap_or(Value::Null);
    result.insert("source".into(), Value::String(PROVIDER.into()));
    result.insert("publisher".into(), Value::String(owner.into()));
    result.insert("source_url".into(), Value::String(page_url.into()));
    result.insert(
        "upstream_revision".into(),
        Value::String(upstream_revision.into()),
    );
    result.insert(
        "upstream_content_hash".into(),
        Value::String(upstream_content_hash.into()),
    );
    result.insert(
        "verification".into(),
        json!({
            "decision": "pass",
            "security_status": "clean",
            "checked_at": checked_at,
        }),
    );
    Ok(Value::Object(result))
}

pub fn op_approved_url(payload: &Value) -> StudioResult<Value> {
    let url = payload
        .get("url")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let host_kind = opt_str(payload, "host_kind").unwrap_or("registry");
    let hosts = match host_kind {
        "archive" => ALLOWED_ARCHIVE_HOSTS,
        _ => ALLOWED_REGISTRY_HOSTS,
    };
    Ok(Value::Bool(approved_https_url(&url, hosts)))
}

pub fn op_retry_after(payload: &Value) -> StudioResult<Value> {
    let raw = payload.get("raw").and_then(Value::as_str);
    Ok(parse_retry_after(raw)
        .map(Value::from)
        .unwrap_or(Value::Null))
}

pub fn op_build_catalog_id(payload: &Value) -> StudioResult<Value> {
    let owner = payload
        .get("owner")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let slug = payload
        .get("slug")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    Ok(Value::String(build_clawhub_catalog_id(&owner, &slug)?))
}

pub fn op_parse_catalog_id(payload: &Value) -> StudioResult<Value> {
    let cid = payload
        .get("catalog_id")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    match parse_clawhub_catalog_id(&cid)? {
        Some((owner, slug)) => Ok(json!([owner, slug])),
        None => Ok(Value::Null),
    }
}

pub fn op_check_fetch_response(payload: &Value) -> StudioResult<Value> {
    let url = payload
        .get("url")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let final_url = payload
        .get("final_url")
        .filter(|v| json_truthy(v))
        .map(py_val_to_str_or_empty)
        .unwrap_or_else(|| url.clone());
    let host_kind = opt_str(payload, "host_kind").unwrap_or("registry");
    let hosts = match host_kind {
        "archive" => ALLOWED_ARCHIVE_HOSTS,
        _ => ALLOWED_REGISTRY_HOSTS,
    };
    let status = payload
        .get("status_code")
        .and_then(Value::as_i64)
        .unwrap_or(200);
    if status == 429 {
        let ra = parse_retry_after(payload.get("retry_after_header").and_then(Value::as_str));
        return Err(online_err(
            "The online skill registry is rate-limited; try again later.",
            "online_rate_limited",
            503,
            ra,
        ));
    }
    if status == 401 || status == 403 {
        return Err(online_err(
            "The selected online skill is not publicly installable.",
            "online_access_blocked",
            409,
            None,
        ));
    }
    if status == 404 || status == 410 {
        return Err(online_err(
            "The selected online skill release is no longer available.",
            "online_release_not_found",
            404,
            None,
        ));
    }
    if status >= 400 {
        return Ok(json!({
            "raise_for_status": true,
            "content_type": "",
            "invalid_content_length": false,
        }));
    }
    if !approved_https_url(&final_url, hosts) {
        return Err(online_err(
            "Online skill download redirected outside its trusted host.",
            "online_redirect_rejected",
            502,
            None,
        ));
    }
    let max_bytes = payload
        .get("max_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(50 * 1024 * 1024);
    let mut invalid_cl = false;
    if let Some(cl) = payload
        .get("content_length")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        match cl.trim().parse::<i64>() {
            Ok(n) if n > (max_bytes as i64) => {
                return Err(online_err(
                    "Online skill response exceeded the product byte budget.",
                    "online_response_too_large",
                    413,
                    None,
                ));
            }
            Ok(_) => {}
            Err(_) => {
                invalid_cl = true;
            }
        }
    }
    let content_type = payload
        .get("content_type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    Ok(json!({
        "raise_for_status": false,
        "content_type": content_type,
        "invalid_content_length": invalid_cl,
    }))
}

pub fn op_validate_search_payload(payload: &Value) -> StudioResult<Value> {
    let body = payload.get("body").unwrap_or(&Value::Null);
    let Some(rows) = body.get("results").and_then(Value::as_array) else {
        return Err(online_err(
            "ClawHub search returned an invalid result list.",
            "online_invalid_response",
            502,
            None,
        ));
    };
    let mut normalized: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for row in rows.iter().take(RAW_SEARCH_LIMIT) {
        let Some(candidate) = normalize_search_row(row) else {
            continue;
        };
        let cid = candidate["catalog_id"].as_str().unwrap_or("").to_string();
        if seen.insert(cid) {
            normalized.push(candidate);
        }
    }
    Ok(Value::Array(normalized))
}

pub fn op_filter_candidates(payload: &Value) -> StudioResult<Value> {
    let query = opt_str(payload, "query").unwrap_or("");
    let candidates = payload
        .get("candidates")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let include_fallbacks = payload
        .get("include_fallbacks")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let total = candidates.len();
    let kept: Vec<Value> = candidates
        .into_iter()
        .filter(|row| !prefix_only_match(query, row))
        .collect();
    let rejected = total - kept.len();
    let fallbacks = if include_fallbacks && kept.is_empty() {
        fallback_queries(query)
    } else {
        Vec::new()
    };

    Ok(json!({
        "kept": kept,
        "rejected_count": rejected,
        "fallback_queries": fallbacks,
    }))
}

pub fn op_validate_verify_envelope(payload: &Value) -> StudioResult<Value> {
    let owner = opt_str(payload, "owner").unwrap_or("");
    let slug = opt_str(payload, "slug").unwrap_or("");
    let requested_version = opt_str(payload, "requested_version").filter(|s| !s.is_empty());
    let envelope = payload.get("envelope").unwrap_or(&Value::Null);

    let returned_owner = text_val(envelope.get("publisherHandle"), 64).to_lowercase();
    let returned_slug = text_val(envelope.get("slug"), 96).to_lowercase();
    let returned_version = text_val(envelope.get("version"), 64);

    if returned_owner != owner
        || returned_slug != slug
        || !VERSION_RE.is_match(&returned_version)
        || requested_version.is_some_and(|req| returned_version != req)
    {
        return Err(online_err(
            "ClawHub verification identity did not match the request.",
            "online_verification_mismatch",
            409,
            None,
        ));
    }

    let security = envelope.get("security").and_then(Value::as_object);
    let ok = envelope.get("ok") == Some(&Value::Bool(true))
        && envelope.get("decision").and_then(Value::as_str) == Some("pass")
        && security
            .and_then(|s| s.get("status"))
            .and_then(Value::as_str)
            == Some("clean")
        && security.and_then(|s| s.get("passed")) == Some(&Value::Bool(true));
    if !ok {
        return Err(online_err(
            "ClawHub has not produced a clean, installable verification for this exact release.",
            "online_verification_not_clean",
            409,
            None,
        ));
    }

    if let Some(candidate) = payload.get("candidate").and_then(Value::as_object) {
        let mut merged = candidate.clone();
        let cid = build_clawhub_catalog_id(owner, slug)?;
        let version = envelope
            .get("version")
            .map(py_val_to_str_or_empty)
            .unwrap_or_default();
        let page_url = canonical_page_url(envelope.get("pageUrl"));
        let homepage = if !page_url.is_empty() {
            page_url
        } else {
            merged
                .get("homepage")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let author_val =
            first_truthy(&[envelope.get("publisherDisplayName"), merged.get("author")]);
        let author = text_val(author_val, 120);
        let signed = envelope
            .get("signature")
            .and_then(Value::as_object)
            .and_then(|sig| sig.get("status"))
            .is_some_and(|s| !s.is_null() && s.as_str() != Some("unsigned"));

        merged.insert("catalog_id".into(), Value::String(cid.clone()));
        merged.insert("id".into(), Value::String(cid));
        merged.insert("source_revision".into(), Value::String(version));
        merged.insert("verified".into(), Value::Bool(true));
        merged.insert("installable".into(), Value::Bool(true));
        merged.insert("unavailable_reason".into(), Value::String(String::new()));
        merged.insert("homepage".into(), Value::String(homepage));
        merged.insert("author".into(), Value::String(author));
        merged.insert("signed".into(), Value::Bool(signed));
        return Ok(json!({
            "envelope": envelope,
            "candidate": Value::Object(merged),
        }));
    }
    Ok(json!({"envelope": envelope}))
}

pub fn op_summarize_search(payload: &Value) -> StudioResult<Value> {
    let query = opt_str(payload, "query").unwrap_or("");
    let queries = payload
        .get("queries")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let raw_count = payload
        .get("raw_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let rejected_count = payload
        .get("rejected_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let verify_attempted = payload
        .get("verify_attempted")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let include_unverified = payload
        .get("include_unverified")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let limit = normalize_limit(payload.get("limit"));
    let cache_hit = payload
        .get("cache_hit")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let verified_rows = payload
        .get("verified_rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut err_set: BTreeSet<String> = BTreeSet::new();
    let mut max_retry: i64 = 0;
    let mut unavailable_count: u64 = 0;
    for row in &verified_rows {
        if let Some(err) = row
            .get("verification_error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            err_set.insert(err.to_string());
        }
        if let Some(ra) = row.get("retry_after").and_then(Value::as_i64) {
            if ra > max_retry {
                max_retry = ra;
            }
        }
        if !row.get("installable").map(json_truthy).unwrap_or(false) {
            unavailable_count += 1;
        }
    }

    let retry_after: Value = if max_retry > 0 {
        Value::from(max_retry)
    } else {
        Value::Null
    };

    let filtered: Vec<Value> = if include_unverified {
        verified_rows
    } else {
        verified_rows
            .into_iter()
            .filter(|r| r.get("installable").map(json_truthy).unwrap_or(false))
            .collect()
    };
    let rows: Vec<Value> = filtered.into_iter().take(limit).collect();
    let verified_count = rows
        .iter()
        .filter(|r| r.get("verified").map(json_truthy).unwrap_or(false))
        .count();

    Ok(json!({
        "catalog": rows,
        "online": {
            "provider": PROVIDER,
            "attempted": true,
            "ok": true,
            "cached": cache_hit,
            "query": query,
            "result_count": rows.len(),
            "queries": queries,
            "candidate_count": raw_count,
            "relevance_rejected_count": rejected_count,
            "verification_attempted_count": verify_attempted,
            "unavailable_count": unavailable_count,
            "verification_errors": err_set.into_iter().collect::<Vec<_>>(),
            "retry_after": retry_after,
            "verified_count": verified_count,
        },
    }))
}

pub fn op_extract_manifest(payload: &Value) -> StudioResult<Value> {
    let envelope = payload.get("envelope").unwrap_or(&Value::Null);
    let rows = envelope
        .get("artifact")
        .and_then(Value::as_object)
        .and_then(|a| a.get("files"))
        .and_then(Value::as_array);
    let Some(rows) = rows else {
        return Err(online_err(
            "ClawHub verification did not contain a bounded file manifest.",
            "online_manifest_invalid",
            409,
            None,
        ));
    };
    if rows.is_empty() || rows.len() > MAX_MANIFEST_FILES {
        return Err(online_err(
            "ClawHub verification did not contain a bounded file manifest.",
            "online_manifest_invalid",
            409,
            None,
        ));
    }

    let mut manifest = Map::new();
    let mut total: u64 = 0;
    for row in rows {
        let Some(obj) = row.as_object() else {
            return Err(online_err(
                "ClawHub file manifest is invalid.",
                "online_manifest_invalid",
                409,
                None,
            ));
        };
        let path = text_val(obj.get("path"), 512);
        if path.is_empty()
            || path.starts_with('/')
            || path.contains('\\')
            || path.split('/').any(|p| p == "..")
            || manifest.contains_key(&path)
        {
            return Err(online_err(
                "ClawHub file manifest contains an unsafe path.",
                "online_manifest_invalid",
                409,
                None,
            ));
        }
        let size_i64 = match obj.get("size") {
            Some(Value::Number(n)) => n.as_i64(),
            Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
            _ => None,
        }
        .ok_or_else(|| {
            online_err(
                "ClawHub file manifest contains an invalid size.",
                "online_manifest_invalid",
                409,
                None,
            )
        })?;
        let digest = obj
            .get("sha256")
            .map(py_val_to_str_or_empty)
            .unwrap_or_default()
            .to_lowercase();
        if size_i64 < 0 || !HEX_64_RE.is_match(&digest) {
            return Err(online_err(
                "ClawHub file manifest contains an invalid digest.",
                "online_manifest_invalid",
                409,
                None,
            ));
        }
        let size = size_i64 as u64;
        total = total.saturating_add(size);
        if total > MAX_PACKAGE_BYTES {
            return Err(online_err(
                "ClawHub package exceeds the 25 MiB product budget.",
                "online_package_too_large",
                413,
                None,
            ));
        }
        manifest.insert(path, json!({"size": size, "sha256": digest}));
    }

    if !manifest.contains_key("SKILL.md") {
        return Err(online_err(
            "ClawHub package manifest does not contain SKILL.md.",
            "online_manifest_invalid",
            409,
            None,
        ));
    }

    let mut ignored_paths: Vec<String> = vec!["_meta.json".into()];
    if let Some(card) = envelope.get("card").and_then(Value::as_object) {
        let card_path = text_val(card.get("path"), 512);
        if !card_path.is_empty() && !manifest.contains_key(&card_path) {
            ignored_paths.push(card_path);
        }
    }

    Ok(json!({
        "manifest": Value::Object(manifest),
        "page_url": canonical_page_url(envelope.get("pageUrl")),
        "hosted_ignored_paths": ignored_paths,
    }))
}

pub fn op_validate_github_handoff(payload: &Value) -> StudioResult<Value> {
    let body = payload.get("body").unwrap_or(&Value::Null);
    if body.get("sourceRef").and_then(Value::as_str) != Some("public-github") {
        return Err(online_err(
            "ClawHub returned an unsupported download descriptor.",
            "online_download_unsupported",
            409,
            None,
        ));
    }
    let repo = body
        .get("repo")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let commit = body
        .get("commit")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default()
        .to_lowercase();
    let subdir = body
        .get("path")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default()
        .trim_matches('/')
        .to_string();
    let content_hash = body
        .get("contentHash")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default()
        .to_lowercase();
    let archive_url = body
        .get("archiveUrl")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();

    if !REPO_RE.is_match(&repo)
        || !HEX_40_RE.is_match(&commit)
        || subdir.is_empty()
        || subdir.starts_with('/')
        || subdir.contains('\\')
        || subdir.split('/').any(|p| p == "..")
        || !HEX_64_RE.is_match(&content_hash)
        || !approved_https_url(&archive_url, ALLOWED_ARCHIVE_HOSTS)
    {
        return Err(online_err(
            "ClawHub returned an invalid GitHub source handoff.",
            "online_handoff_invalid",
            409,
            None,
        ));
    }
    let parsed = Url::parse(&archive_url).map_err(|_| {
        online_err(
            "ClawHub returned an invalid GitHub source handoff.",
            "online_handoff_invalid",
            409,
            None,
        )
    })?;
    let expected_path = format!("/{repo}/zip/{commit}");
    if unicode_casefold(parsed.path()) != unicode_casefold(&expected_path) {
        return Err(online_err(
            "ClawHub GitHub handoff did not bind the declared commit.",
            "online_handoff_invalid",
            409,
            None,
        ));
    }

    Ok(json!({
        "archive_url": archive_url,
        "subdir": subdir,
        "commit": commit,
        "content_hash": content_hash,
    }))
}

pub fn op_prepare_install(payload: &Value) -> StudioResult<Value> {
    let cid = payload
        .get("catalog_id")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let Some((owner, slug)) = parse_clawhub_catalog_id(&cid)? else {
        return Err(online_err(
            "Not a ClawHub catalog id.",
            "online_invalid_identity",
            400,
            None,
        ));
    };
    let version = payload
        .get("source_revision")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default()
        .trim()
        .to_string();
    if !VERSION_RE.is_match(&version) {
        return Err(online_err(
            "An exact ClawHub source_revision from search_skills is required.",
            "online_revision_required",
            400,
            None,
        ));
    }
    let scope = opt_str(payload, "scope").unwrap_or("");
    let project_path = opt_str(payload, "project_path").filter(|s| !s.is_empty());
    if scope != "project" && scope != "global" {
        return Err(online_err(
            format!("Invalid skill scope: {}", py_repr_str(scope)),
            "invalid_scope",
            400,
            None,
        ));
    }
    if scope == "project" && project_path.is_none() {
        return Err(online_err(
            "Project scope requires an attached project.",
            "project_required",
            400,
            None,
        ));
    }
    let canonical_id = build_clawhub_catalog_id(&owner, &slug)?;
    Ok(json!({
        "owner": owner,
        "slug": slug,
        "version": version,
        "catalog_id": canonical_id,
    }))
}

pub fn op_validate_verify_version(payload: &Value) -> StudioResult<Value> {
    let version = opt_str(payload, "version").filter(|s| !s.is_empty());
    if let Some(v) = version {
        if !VERSION_RE.is_match(v) {
            return Err(online_err(
                "Invalid online skill version.",
                "online_invalid_revision",
                400,
                None,
            ));
        }
    }
    Ok(Value::Bool(true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_catalog_id_and_handoff() {
        let id = build_clawhub_catalog_id("Alice", "Demo").unwrap();
        assert_eq!(id, "clawhub.alice.demo");
        assert_eq!(
            parse_clawhub_catalog_id("clawhub.alice.demo").unwrap(),
            Some(("alice".into(), "demo".into()))
        );
        assert_eq!(parse_clawhub_catalog_id("xlsx-skill").unwrap(), None);

        let commit = "a".repeat(40);
        let handoff = op_validate_github_handoff(&json!({
            "body": {
                "sourceRef": "public-github",
                "repo": "example/repo",
                "commit": commit,
                "path": "skills/demo",
                "contentHash": "b".repeat(64),
                "archiveUrl": format!("https://codeload.github.com/example/repo/zip/{}", "a".repeat(40)),
            }
        }))
        .unwrap();
        assert_eq!(handoff["subdir"], "skills/demo");
    }

    #[test]
    fn test_query_truncation_160() {
        let q = "A".repeat(200);
        assert_eq!(normalize_query(&q), "a".repeat(160));
    }
}
