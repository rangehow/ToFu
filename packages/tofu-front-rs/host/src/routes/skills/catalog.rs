//! Online ClawHub / GitHub skill catalog search, verification caching, and archive installer.

use super::discovery::{py_truthy, read_skill_package_record, scan_skills, SkillReadOutcome};
use super::{decode_proxy_path_arg, owner_global_skills_dir, sealed_catalog, INSTALL_MAX_BYTES};
use crate::auth::AuthContext;
use crate::routes::http_client;
use crate::routes::memory::value_as_py_str;
use crate::routes::{
    now_millis, parse_json_body, percent_encode_component, query_param, require_owner_id,
    sort_json_value, v4_bad_request, v4_conditional_read_response, v4_internal_error,
    v4_json_response, v4_problem_with_code, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tofu_core_utils::resilient_http::parse_retry_after_header;
use tofu_knowledge_studio::skills::installer;
use url::Url;

const CLAWHUB_BASE_URL: &str = "https://clawhub.ai";
const CLAWHUB_ALLOWED_HOSTS: &[&str] = &["clawhub.ai"];
const CODELOAD_ALLOWED_HOSTS: &[&str] = &["codeload.github.com"];
const CLAWHUB_SEARCH_TIMEOUT_SECS: u64 = 8;
const CLAWHUB_JSON_MAX_BYTES: usize = 2 * 1024 * 1024;
const CATALOG_DOWNLOAD_TIMEOUT_SECS: u64 = 60;
const CATALOG_DOWNLOAD_MAX_BYTES: usize = 50 * 1024 * 1024;
const CLAWHUB_CACHE_TTL: Duration = Duration::from_secs(300);
const CLAWHUB_FAILURE_TTL: Duration = Duration::from_secs(30);
const CLAWHUB_SEARCH_CACHE_MAX: usize = 64;
const CLAWHUB_VERIFY_CACHE_MAX: usize = 256;
const CLAWHUB_FAILURE_CACHE_MAX: usize = 32;
const CLAWHUB_VERIFY_CONCURRENCY: usize = 4;
const CLAWHUB_MAX_MANIFEST_FILES: usize = 2_000;

struct BoundedTtlCache<K, V> {
    ttl: Duration,
    max_entries: usize,
    entries: Vec<(K, Instant, V)>,
}

impl<K: PartialEq, V: Clone> BoundedTtlCache<K, V> {
    fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            ttl,
            max_entries: max_entries.max(1),
            entries: Vec::new(),
        }
    }

    fn get(&mut self, key: &K, now: Instant) -> Option<V> {
        let idx = self.entries.iter().position(|(k, _, _)| k == key)?;
        if now.duration_since(self.entries[idx].1) >= self.ttl {
            self.entries.remove(idx);
            return None;
        }
        let entry = self.entries.remove(idx);
        let value = entry.2.clone();
        self.entries.push(entry);
        Some(value)
    }

    fn insert(&mut self, key: K, value: V, now: Instant) {
        self.entries.retain(|(k, _, _)| k != &key);
        if self.entries.len() >= self.max_entries {
            let ttl = self.ttl;
            self.entries
                .retain(|(_, ts, _)| now.duration_since(*ts) < ttl);
        }
        while self.entries.len() >= self.max_entries {
            self.entries.remove(0);
        }
        self.entries.push((key, now, value));
    }
}

#[derive(Clone, Debug)]
struct ClawHubSearchHit {
    owner: String,
    slug: String,
    name: String,
    description: String,
    tags: Vec<String>,
    author: String,
    homepage: String,
    featured: bool,
    official: bool,
    downloads: i64,
    version: String,
}

#[derive(Clone, Debug)]
struct ClawHubVerifiedMeta {
    version: String,
    homepage: String,
    author: String,
    signed: bool,
}

#[derive(Clone, Debug)]
struct ClawHubFailure {
    code: String,
    detail: String,
    retry_after: Option<i64>,
    status: StatusCode,
}

impl ClawHubFailure {
    fn new(
        status: StatusCode,
        code: impl Into<String>,
        detail: impl Into<String>,
        retry_after: Option<i64>,
    ) -> Self {
        Self {
            code: code.into(),
            detail: detail.into(),
            retry_after,
            status,
        }
    }
}

fn clawhub_search_cache() -> &'static Mutex<BoundedTtlCache<(String, usize), Vec<ClawHubSearchHit>>>
{
    static CACHE: OnceLock<Mutex<BoundedTtlCache<(String, usize), Vec<ClawHubSearchHit>>>> =
        OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(BoundedTtlCache::new(
            CLAWHUB_CACHE_TTL,
            CLAWHUB_SEARCH_CACHE_MAX,
        ))
    })
}

fn clawhub_verify_cache(
) -> &'static Mutex<BoundedTtlCache<(String, String, String), ClawHubVerifiedMeta>> {
    static CACHE: OnceLock<Mutex<BoundedTtlCache<(String, String, String), ClawHubVerifiedMeta>>> =
        OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(BoundedTtlCache::new(
            CLAWHUB_CACHE_TTL,
            CLAWHUB_VERIFY_CACHE_MAX,
        ))
    })
}

fn clawhub_failure_cache() -> &'static Mutex<BoundedTtlCache<String, ClawHubFailure>> {
    static CACHE: OnceLock<Mutex<BoundedTtlCache<String, ClawHubFailure>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(BoundedTtlCache::new(
            CLAWHUB_FAILURE_TTL,
            CLAWHUB_FAILURE_CACHE_MAX,
        ))
    })
}

fn clawhub_owner_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[a-z0-9][a-z0-9_-]{0,63}\z").expect("valid clawhub owner re"))
}

fn clawhub_slug_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[a-z0-9][a-z0-9_-]{0,95}\z").expect("valid clawhub slug re"))
}

fn clawhub_version_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\A[0-9A-Za-z][0-9A-Za-z._+-]{0,63}\z").expect("valid clawhub version re")
    })
}

fn hex_40_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[0-9a-f]{40}\z").expect("valid hex 40 re"))
}

fn hex_64_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[0-9a-f]{64}\z").expect("valid hex 64 re"))
}

fn github_repo_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\A[A-Za-z0-9_.-]{1,100}/[A-Za-z0-9_.-]{1,100}\z").expect("valid repo re")
    })
}

fn env_disables_online(raw: Option<&str>) -> bool {
    raw.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
    })
}

fn online_catalog_enabled() -> bool {
    !env_disables_online(std::env::var("TOFU_SKILLS_ONLINE_CATALOG").ok().as_deref())
        && !env_disables_online(
            std::env::var("TOFU_SKILLS_ONLINE_DISCOVERY")
                .ok()
                .as_deref(),
        )
}

fn online_disabled_search_payload(query: &str) -> Value {
    json!({
        "catalog": [],
        "online": {
            "provider": "clawhub",
            "attempted": false,
            "ok": false,
            "cached": false,
            "query": query,
            "error": "online_disabled",
            "verified_count": 0,
        }
    })
}

fn is_clawhub_skill_id(skill_id: &str) -> bool {
    skill_id.starts_with("clawhub:") || skill_id.starts_with("clawhub.")
}

fn parse_clawhub_skill_id(skill_id: &str) -> Option<(String, String)> {
    let trimmed = skill_id.trim().to_ascii_lowercase();
    let (owner, slug) = if let Some(rest) = trimmed.strip_prefix("clawhub:") {
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() != 2 {
            return None;
        }
        (parts[0], parts[1])
    } else {
        let rest = trimmed.strip_prefix("clawhub.")?;
        let parts: Vec<&str> = rest.split('.').collect();
        if parts.len() != 2 {
            return None;
        }
        (parts[0], parts[1])
    };
    if !clawhub_owner_re().is_match(owner) || !clawhub_slug_re().is_match(slug) {
        return None;
    }
    let display = format!("clawhub:{owner}/{slug}");
    if display.len() > 128 {
        return None;
    }
    Some((owner.to_owned(), slug.to_owned()))
}

fn approved_https_url(raw: &str, allowed_hosts: &[&str]) -> bool {
    if raw.is_empty() || raw.contains('\r') || raw.contains('\n') || raw.contains('\t') {
        return false;
    }
    let Ok(parsed) = Url::parse(raw) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if !allowed_hosts.contains(&host) {
        return false;
    }
    if parsed.authority().contains('@') {
        return false;
    }
    matches!(parsed.port(), None | Some(443))
}

fn clean_catalog_text(raw: &str, max_chars: usize) -> String {
    let sanitized: String = raw
        .chars()
        .map(|ch| {
            if ch == '\n' || ch == '\t' || (ch as u32) >= 32 {
                ch
            } else {
                ' '
            }
        })
        .collect();
    let collapsed = sanitized.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(max_chars).collect()
}

fn catalog_text_val(val: Option<&Value>, max_chars: usize) -> String {
    clean_catalog_text(&value_as_py_str(val), max_chars)
}

fn first_truthy_val<'a>(candidates: &[Option<&'a Value>]) -> Option<&'a Value> {
    candidates.iter().flatten().copied().find(|v| py_truthy(v))
}

fn canonical_clawhub_page_url(val: Option<&Value>) -> String {
    let mut raw = catalog_text_val(val, 2_048);
    if raw.starts_with('/') {
        raw = format!("{CLAWHUB_BASE_URL}{raw}");
    }
    if approved_https_url(&raw, CLAWHUB_ALLOWED_HOSTS) {
        raw
    } else {
        String::new()
    }
}

fn parse_retry_after_at(raw: Option<&str>, now_ms: u64) -> Option<i64> {
    let (secs, _) = parse_retry_after_header(raw?, now_ms);
    Some(secs?.clamp(1, 3_600) as i64)
}

fn parse_retry_after(raw: Option<&str>) -> Option<i64> {
    parse_retry_after_at(raw, u64::try_from(now_millis()).unwrap_or(0))
}

fn map_clawhub_http_status(
    status: u16,
    headers: &HashMap<String, String>,
) -> Result<(), ClawHubFailure> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    if status == 429 {
        let retry_after = parse_retry_after(headers.get("retry-after").map(String::as_str));
        return Err(ClawHubFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "online_rate_limited",
            "The online skill registry is rate-limited; try again later.",
            retry_after,
        ));
    }
    if status == 401 || status == 403 {
        return Err(ClawHubFailure::new(
            StatusCode::FORBIDDEN,
            "online_access_blocked",
            "The selected online skill is not publicly installable.",
            None,
        ));
    }
    if status == 404 || status == 410 {
        return Err(ClawHubFailure::new(
            StatusCode::NOT_FOUND,
            "online_release_not_found",
            "The selected online skill release is no longer available.",
            None,
        ));
    }
    Err(ClawHubFailure::new(
        StatusCode::BAD_GATEWAY,
        "online_upstream_error",
        format!("ClawHub returned HTTP {status}"),
        None,
    ))
}

fn map_outbound_err(err: http_client::OutboundError) -> ClawHubFailure {
    if err.timed_out {
        ClawHubFailure::new(
            StatusCode::GATEWAY_TIMEOUT,
            "online_timeout",
            err.detail,
            None,
        )
    } else {
        ClawHubFailure::new(
            StatusCode::BAD_GATEWAY,
            "online_unavailable",
            err.detail,
            None,
        )
    }
}

fn parse_clawhub_search_hits(body: &[u8]) -> Result<Vec<ClawHubSearchHit>, ClawHubFailure> {
    let parsed: Value = serde_json::from_slice(body).map_err(|_| {
        ClawHubFailure::new(
            StatusCode::BAD_GATEWAY,
            "online_invalid_response",
            "ClawHub search returned invalid JSON.",
            None,
        )
    })?;
    let rows = parsed
        .get("results")
        .or_else(|| parsed.get("items"))
        .or_else(|| parsed.get("skills"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ClawHubFailure::new(
                StatusCode::BAD_GATEWAY,
                "online_invalid_response",
                "ClawHub search returned an invalid result list.",
                None,
            )
        })?;
    let empty = Map::new();
    let mut hits = Vec::new();
    let mut seen = HashSet::new();
    for row in rows.iter().take(12) {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let owner_obj = obj
            .get("owner")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let owner_str_val = obj.get("owner").filter(|v| v.is_string());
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
        let stats = obj
            .get("stats")
            .and_then(Value::as_object)
            .filter(|m| !m.is_empty())
            .or_else(|| native_skill.get("stats").and_then(Value::as_object))
            .unwrap_or(&empty);

        let owner_val = first_truthy_val(&[
            obj.get("ownerHandle"),
            owner_obj.get("handle"),
            owner_str_val,
            publisher.get("handle"),
            native.get("ownerHandle"),
        ]);
        let owner = catalog_text_val(owner_val, 64).to_ascii_lowercase();
        let slug = catalog_text_val(obj.get("slug"), 96).to_ascii_lowercase();
        if !clawhub_owner_re().is_match(&owner) || !clawhub_slug_re().is_match(&slug) {
            continue;
        }
        let display_id = format!("clawhub:{owner}/{slug}");
        if display_id.len() > 128 || !seen.insert(display_id) {
            continue;
        }

        let mut tags = Vec::new();
        if let Some(arr) = obj
            .get("topics")
            .or_else(|| native_skill.get("topics"))
            .or_else(|| obj.get("tags"))
            .and_then(Value::as_array)
        {
            for item in arr.iter().take(12) {
                let tag = catalog_text_val(Some(item), 64);
                if !tag.is_empty() {
                    tags.push(tag);
                }
            }
        }

        let downloads = match first_truthy_val(&[obj.get("downloads"), stats.get("downloads")]) {
            Some(Value::Number(n)) => n
                .as_i64()
                .or_else(|| n.as_f64().map(|f| f as i64))
                .unwrap_or(0),
            Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
            Some(Value::Bool(b)) => i64::from(*b),
            _ => 0,
        }
        .clamp(0, i32::MAX as i64);

        let mut version = catalog_text_val(
            first_truthy_val(&[obj.get("version"), obj.get("latestVersion")]),
            64,
        );
        if !version.is_empty() && !clawhub_version_re().is_match(&version) {
            version.clear();
        }

        let author =
            first_truthy_val(&[publisher.get("displayName"), owner_obj.get("displayName")])
                .map(|v| catalog_text_val(Some(v), 120))
                .unwrap_or_else(|| clean_catalog_text(&owner, 120));
        let official = obj.get("official").is_some_and(py_truthy)
            || publisher.get("official").is_some_and(py_truthy);
        let name = first_truthy_val(&[
            obj.get("displayName"),
            native_skill.get("displayName"),
            obj.get("name"),
        ])
        .map(|v| catalog_text_val(Some(v), 160))
        .unwrap_or_else(|| clean_catalog_text(&slug, 160));
        let description = catalog_text_val(
            first_truthy_val(&[
                obj.get("summary"),
                obj.get("description"),
                native_skill.get("summary"),
            ]),
            400,
        );
        let canonical_raw = if let Some(links) = obj.get("links").and_then(Value::as_object) {
            first_truthy_val(&[
                obj.get("canonicalUrl"),
                links.get("canonical"),
                obj.get("homepage"),
            ])
        } else {
            first_truthy_val(&[obj.get("canonicalUrl"), obj.get("homepage")])
        };
        let mut homepage = canonical_clawhub_page_url(canonical_raw);
        if homepage.is_empty() {
            homepage = format!("{CLAWHUB_BASE_URL}/{owner}/{slug}");
        }
        let featured = obj.get("featured").is_some_and(py_truthy) || official;

        hits.push(ClawHubSearchHit {
            owner,
            slug,
            name,
            description,
            tags,
            author,
            homepage,
            featured,
            official,
            downloads,
            version,
        });
    }
    Ok(hits)
}

fn validate_clawhub_verify_envelope(
    envelope: &Value,
    owner: &str,
    slug: &str,
    requested_version: Option<&str>,
) -> Result<ClawHubVerifiedMeta, ClawHubFailure> {
    let Some(obj) = envelope.as_object() else {
        return Err(ClawHubFailure::new(
            StatusCode::BAD_GATEWAY,
            "online_invalid_response",
            "ClawHub verification returned a non-object response.",
            None,
        ));
    };
    let returned_owner = catalog_text_val(
        first_truthy_val(&[
            obj.get("publisherHandle"),
            obj.get("ownerHandle"),
            obj.get("owner").filter(|v| v.is_string()),
        ]),
        64,
    )
    .to_ascii_lowercase();
    let returned_slug = catalog_text_val(obj.get("slug"), 96).to_ascii_lowercase();
    let returned_version = catalog_text_val(obj.get("version"), 64);

    if returned_owner != owner
        || returned_slug != slug
        || !clawhub_version_re().is_match(&returned_version)
        || requested_version.is_some_and(|req| returned_version != req)
    {
        return Err(ClawHubFailure::new(
            StatusCode::FORBIDDEN,
            "online_verification_mismatch",
            "ClawHub verification identity did not match the requested skill.",
            None,
        ));
    }

    let security = obj.get("security").and_then(Value::as_object);
    let clean = obj.get("ok") == Some(&Value::Bool(true))
        && obj.get("decision").and_then(Value::as_str) == Some("pass")
        && security
            .and_then(|s| s.get("status"))
            .and_then(Value::as_str)
            == Some("clean")
        && security
            .and_then(|s| s.get("passed"))
            .is_none_or(|v| v == &Value::Bool(true));
    if !clean {
        return Err(ClawHubFailure::new(
            StatusCode::FORBIDDEN,
            "online_verification_not_clean",
            "ClawHub has not produced a clean, installable verification for this exact release.",
            None,
        ));
    }

    let homepage = canonical_clawhub_page_url(obj.get("pageUrl"));
    let author = catalog_text_val(obj.get("publisherDisplayName"), 120);
    let signed = obj
        .get("signature")
        .and_then(Value::as_object)
        .and_then(|sig| sig.get("status"))
        .is_some_and(|s| !s.is_null() && s.as_str() != Some("unsigned"));

    Ok(ClawHubVerifiedMeta {
        version: returned_version,
        homepage,
        author,
        signed,
    })
}

async fn fetch_clawhub_verify_envelope(
    owner: &str,
    slug: &str,
    requested_version: Option<&str>,
) -> Result<(Value, ClawHubVerifiedMeta), ClawHubFailure> {
    if let Some(ver) = requested_version.filter(|v| !v.is_empty()) {
        if !clawhub_version_re().is_match(ver) {
            return Err(ClawHubFailure::new(
                StatusCode::BAD_REQUEST,
                "online_invalid_revision",
                "Invalid online skill version.",
                None,
            ));
        }
    }
    let enc_slug = percent_encode_component(slug);
    let enc_owner = percent_encode_component(owner);
    let ver_param = match requested_version.filter(|v| !v.is_empty()) {
        Some(v) => format!("version={}", percent_encode_component(v)),
        None => "tag=latest".to_owned(),
    };
    let url = format!(
        "{CLAWHUB_BASE_URL}/api/v1/skills/{enc_slug}/verify?owner={enc_owner}&ownerHandle={enc_owner}&{ver_param}"
    );
    let req_headers = [
        ("Accept".to_owned(), "application/json".to_owned()),
        ("User-Agent".to_owned(), "tofu-front-host".to_owned()),
    ];
    let resp = http_client::request_bytes(
        "GET",
        &url,
        &req_headers,
        None,
        CLAWHUB_SEARCH_TIMEOUT_SECS,
        false,
        CLAWHUB_JSON_MAX_BYTES,
    )
    .await
    .map_err(map_outbound_err)?;
    map_clawhub_http_status(resp.status, &resp.headers)?;
    let envelope: Value = serde_json::from_slice(&resp.body).map_err(|_| {
        ClawHubFailure::new(
            StatusCode::BAD_GATEWAY,
            "online_invalid_response",
            "ClawHub verification returned invalid JSON.",
            None,
        )
    })?;
    let meta = validate_clawhub_verify_envelope(&envelope, owner, slug, requested_version)?;
    Ok((envelope, meta))
}

async fn verify_clawhub_candidate_cached(
    hit: ClawHubSearchHit,
) -> (
    ClawHubSearchHit,
    Result<ClawHubVerifiedMeta, ClawHubFailure>,
) {
    let ver_key = if hit.version.is_empty() {
        "latest".to_owned()
    } else {
        hit.version.clone()
    };
    let cache_key = (hit.owner.clone(), hit.slug.clone(), ver_key.clone());
    let fail_key = format!("verify:{}/{}:{ver_key}", hit.owner, hit.slug);
    let now = Instant::now();
    let cached = {
        clawhub_verify_cache()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&cache_key, now)
    };
    if let Some(cached) = cached {
        return (hit, Ok(cached));
    }
    let failed = {
        clawhub_failure_cache()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&fail_key, now)
    };
    if let Some(failed) = failed {
        return (hit, Err(failed));
    }
    let req_ver = (!hit.version.is_empty()).then_some(hit.version.as_str());
    match fetch_clawhub_verify_envelope(&hit.owner, &hit.slug, req_ver).await {
        Ok((_env, meta)) => {
            clawhub_verify_cache()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(cache_key, meta.clone(), Instant::now());
            (hit, Ok(meta))
        }
        Err(err) => {
            clawhub_failure_cache()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(fail_key, err.clone(), Instant::now());
            (hit, Err(err))
        }
    }
}

fn extract_clawhub_manifest(
    envelope: &Value,
) -> Result<(Option<Map<String, Value>>, Vec<String>, String), ClawHubFailure> {
    let page_url = canonical_clawhub_page_url(envelope.get("pageUrl"));
    let mut ignored_paths = vec!["_meta.json".to_owned()];

    let files_opt = envelope
        .get("artifact")
        .and_then(Value::as_object)
        .and_then(|a| a.get("files"));
    let Some(files_val) = files_opt.filter(|v| !v.is_null()) else {
        if let Some(card_path) = envelope
            .get("card")
            .and_then(Value::as_object)
            .and_then(|c| c.get("path"))
            .map(|v| catalog_text_val(Some(v), 512))
            .filter(|s| !s.is_empty())
        {
            ignored_paths.push(card_path);
        }
        return Ok((None, ignored_paths, page_url));
    };
    let Some(rows) = files_val.as_array() else {
        return Err(ClawHubFailure::new(
            StatusCode::BAD_REQUEST,
            "online_manifest_invalid",
            "ClawHub verification returned an invalid file manifest.",
            None,
        ));
    };
    if rows.is_empty() || rows.len() > CLAWHUB_MAX_MANIFEST_FILES {
        return Err(ClawHubFailure::new(
            StatusCode::BAD_REQUEST,
            "online_manifest_invalid",
            "ClawHub verification did not contain a bounded file manifest.",
            None,
        ));
    }
    let mut manifest = Map::new();
    let mut total: u64 = 0;
    for row in rows {
        let Some(obj) = row.as_object() else {
            return Err(ClawHubFailure::new(
                StatusCode::BAD_REQUEST,
                "online_manifest_invalid",
                "ClawHub file manifest entry is invalid.",
                None,
            ));
        };
        let path = catalog_text_val(obj.get("path"), 512);
        if path.is_empty()
            || path.starts_with('/')
            || path.contains('\\')
            || path.split('/').any(|p| p == "..")
            || manifest.contains_key(&path)
        {
            return Err(ClawHubFailure::new(
                StatusCode::BAD_REQUEST,
                "online_manifest_invalid",
                "ClawHub file manifest contains an unsafe path.",
                None,
            ));
        }
        let size_i64 = match obj.get("size") {
            Some(Value::Number(n)) => n.as_i64(),
            Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
            _ => None,
        }
        .ok_or_else(|| {
            ClawHubFailure::new(
                StatusCode::BAD_REQUEST,
                "online_manifest_invalid",
                "ClawHub file manifest contains an invalid size.",
                None,
            )
        })?;
        let digest = value_as_py_str(obj.get("sha256")).to_ascii_lowercase();
        if size_i64 < 0 || !hex_64_re().is_match(&digest) {
            return Err(ClawHubFailure::new(
                StatusCode::BAD_REQUEST,
                "online_manifest_invalid",
                "ClawHub file manifest contains an invalid digest.",
                None,
            ));
        }
        let size = size_i64 as u64;
        total = total.saturating_add(size);
        if total > INSTALL_MAX_BYTES as u64 {
            return Err(ClawHubFailure::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "online_package_too_large",
                "ClawHub package exceeds the 25 MiB product budget.",
                None,
            ));
        }
        manifest.insert(path, json!({ "size": size, "sha256": digest }));
    }
    if !manifest.contains_key("SKILL.md") {
        return Err(ClawHubFailure::new(
            StatusCode::BAD_REQUEST,
            "online_manifest_invalid",
            "ClawHub package manifest does not contain SKILL.md.",
            None,
        ));
    }
    if let Some(card_path) = envelope
        .get("card")
        .and_then(Value::as_object)
        .and_then(|c| c.get("path"))
        .map(|v| catalog_text_val(Some(v), 512))
        .filter(|s| !s.is_empty() && !manifest.contains_key(s))
    {
        ignored_paths.push(card_path);
    }
    Ok((Some(manifest), ignored_paths, page_url))
}

fn validate_clawhub_github_handoff(body: &Value) -> Result<(String, String), ClawHubFailure> {
    if body.get("sourceRef").and_then(Value::as_str) != Some("public-github") {
        return Err(ClawHubFailure::new(
            StatusCode::BAD_GATEWAY,
            "online_download_unsupported",
            "ClawHub returned an unsupported download descriptor.",
            None,
        ));
    }
    let repo = value_as_py_str(body.get("repo"));
    let commit = value_as_py_str(body.get("commit")).to_ascii_lowercase();
    let subdir = value_as_py_str(body.get("path"))
        .trim_matches('/')
        .to_owned();
    let content_hash = value_as_py_str(body.get("contentHash")).to_ascii_lowercase();
    let archive_url = value_as_py_str(body.get("archiveUrl"));
    if !github_repo_re().is_match(&repo)
        || !hex_40_re().is_match(&commit)
        || subdir.is_empty()
        || subdir.starts_with('/')
        || subdir.contains('\\')
        || subdir.split('/').any(|p| p == "..")
        || !hex_64_re().is_match(&content_hash)
        || !archive_url.starts_with("https://codeload.github.com/")
        || !approved_https_url(&archive_url, CODELOAD_ALLOWED_HOSTS)
    {
        return Err(ClawHubFailure::new(
            StatusCode::BAD_GATEWAY,
            "online_handoff_invalid",
            "ClawHub returned an invalid GitHub source handoff.",
            None,
        ));
    }
    let Ok(parsed) = Url::parse(&archive_url) else {
        return Err(ClawHubFailure::new(
            StatusCode::BAD_GATEWAY,
            "online_handoff_invalid",
            "ClawHub returned an invalid GitHub source handoff.",
            None,
        ));
    };
    let expected_path = format!("/{repo}/zip/{commit}");
    if !parsed.path().eq_ignore_ascii_case(&expected_path) {
        return Err(ClawHubFailure::new(
            StatusCode::BAD_GATEWAY,
            "online_handoff_invalid",
            "ClawHub GitHub handoff did not bind the declared commit.",
            None,
        ));
    }
    Ok((archive_url, subdir))
}

pub(super) async fn handle_catalog_search(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_user_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let q = query_param(query, "q")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    if q.is_empty() {
        return Some(v4_bad_request(method, "q is required", path, request_id));
    }
    if q.chars().count() > 160 {
        return Some(v4_bad_request(
            method,
            "q exceeds 160 characters",
            path,
            request_id,
        ));
    }
    let limit_raw = query_param(query, "limit").unwrap_or_else(|| "8".to_owned());
    let limit_slice: String = limit_raw.chars().take(16).collect();
    let Ok(limit) = limit_slice.trim().parse::<i64>() else {
        return Some(v4_bad_request(
            method,
            "limit must be an integer",
            path,
            request_id,
        ));
    };
    if !(1..=8).contains(&limit) {
        return Some(v4_bad_request(
            method,
            "limit must be between 1 and 8",
            path,
            request_id,
        ));
    }
    let normalized_q = clean_catalog_text(&q, 160).to_ascii_lowercase();
    if !online_catalog_enabled() {
        return Some(v4_conditional_read_response(
            method,
            headers,
            &online_disabled_search_payload(&normalized_q),
            request_id,
        ));
    }

    let limit_usize = limit as usize;
    let search_fail_key = format!("search:{normalized_q}");
    let recent_fail = {
        clawhub_failure_cache()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&search_fail_key, Instant::now())
    };
    if let Some(recent_fail) = recent_fail {
        let payload = json!({
            "catalog": [],
            "online": {
                "provider": "clawhub",
                "attempted": true,
                "ok": false,
                "cached": true,
                "query": normalized_q,
                "error": recent_fail.code,
                "retry_after": recent_fail.retry_after,
                "verified_count": 0,
            }
        });
        return Some(v4_conditional_read_response(
            method, headers, &payload, request_id,
        ));
    }

    let cache_key = (normalized_q.clone(), limit_usize);
    let mut cache_hit = false;
    let cached_hits = {
        clawhub_search_cache()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&cache_key, Instant::now())
    };
    let hits = if let Some(cached) = cached_hits {
        cache_hit = true;
        cached
    } else {
        let search_url = format!(
            "{CLAWHUB_BASE_URL}/api/v1/search?q={}&limit={limit_usize}",
            percent_encode_component(&normalized_q),
        );
        let req_headers = [
            ("Accept".to_owned(), "application/json".to_owned()),
            ("User-Agent".to_owned(), "tofu-front-host".to_owned()),
        ];
        let fetched = async {
            let resp = http_client::request_bytes(
                "GET",
                &search_url,
                &req_headers,
                None,
                CLAWHUB_SEARCH_TIMEOUT_SECS,
                false,
                CLAWHUB_JSON_MAX_BYTES,
            )
            .await
            .map_err(map_outbound_err)?;
            map_clawhub_http_status(resp.status, &resp.headers)?;
            parse_clawhub_search_hits(&resp.body)
        }
        .await;
        match fetched {
            Ok(rows) => {
                clawhub_search_cache()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(cache_key, rows.clone(), Instant::now());
                rows
            }
            Err(fail) => {
                clawhub_failure_cache()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(search_fail_key, fail.clone(), Instant::now());
                let payload = json!({
                    "catalog": [],
                    "online": {
                        "provider": "clawhub",
                        "attempted": true,
                        "ok": false,
                        "cached": false,
                        "query": normalized_q,
                        "error": fail.code,
                        "retry_after": fail.retry_after,
                        "verified_count": 0,
                    }
                });
                return Some(v4_conditional_read_response(
                    method, headers, &payload, request_id,
                ));
            }
        }
    };

    let selected: Vec<ClawHubSearchHit> = hits.into_iter().take(limit_usize).collect();
    let total = selected.len();
    let mut verified_slots: Vec<
        Option<(
            ClawHubSearchHit,
            Result<ClawHubVerifiedMeta, ClawHubFailure>,
        )>,
    > = (0..total).map(|_| None).collect();
    let mut join_set = tokio::task::JoinSet::new();
    let mut iter = selected.into_iter().enumerate();
    for _ in 0..CLAWHUB_VERIFY_CONCURRENCY {
        if let Some((idx, hit)) = iter.next() {
            join_set.spawn(async move { (idx, verify_clawhub_candidate_cached(hit).await) });
        }
    }
    while let Some(joined) = join_set.join_next().await {
        if let Ok((idx, outcome)) = joined {
            verified_slots[idx] = Some(outcome);
        }
        if let Some((idx, hit)) = iter.next() {
            join_set.spawn(async move { (idx, verify_clawhub_candidate_cached(hit).await) });
        }
    }

    let project_path = decode_proxy_path_arg(query, "project_path");
    let data_dir = routes.data_dir();
    let installed_packages = crate::spawn_blocking(move || {
        scan_skills(&data_dir, project_path.as_deref(), owner_user_id, false).unwrap_or_default()
    })
    .await
    .unwrap_or_default();

    let mut installed_by_catalog: HashMap<String, (String, String)> = HashMap::new();
    for pkg in &installed_packages {
        let Some(mem_id) = pkg.get("id").and_then(Value::as_str) else {
            continue;
        };
        if let Some(cid) = pkg
            .get("catalog_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let rev = pkg
                .get("source_revision")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            installed_by_catalog.insert(cid.to_owned(), (mem_id.to_owned(), rev));
        }
    }

    let mut catalog = Vec::with_capacity(total);
    let mut verified_count = 0usize;
    let mut max_retry_after: Option<i64> = None;
    for slot in verified_slots.into_iter().flatten() {
        let (hit, verify_res) = slot;
        let display_id = format!("clawhub:{}/{}", hit.owner, hit.slug);
        let dot_id = format!("clawhub.{}.{}", hit.owner, hit.slug);
        let installed = installed_by_catalog
            .get(&display_id)
            .or_else(|| installed_by_catalog.get(&dot_id));
        let (source_revision, verified, signed, installable, unavailable_reason, homepage, author) =
            match verify_res {
                Ok(meta) => {
                    verified_count += 1;
                    let hp = if !meta.homepage.is_empty() {
                        meta.homepage
                    } else {
                        hit.homepage
                    };
                    let au = if !meta.author.is_empty() {
                        meta.author
                    } else {
                        hit.author
                    };
                    (meta.version, true, meta.signed, true, String::new(), hp, au)
                }
                Err(fail) => {
                    if let Some(ra) = fail.retry_after {
                        max_retry_after = Some(max_retry_after.map_or(ra, |cur| cur.max(ra)));
                    }
                    (
                        String::new(),
                        false,
                        false,
                        false,
                        fail.detail,
                        hit.homepage,
                        hit.author,
                    )
                }
            };
        let installed_memory_id = installed.map(|(id, _)| id.clone()).unwrap_or_default();
        let installed_source_revision = installed.map(|(_, rev)| rev.clone()).unwrap_or_default();
        let update_available = !installed_source_revision.is_empty()
            && !source_revision.is_empty()
            && installed_source_revision != source_revision;
        catalog.push(json!({
            "id": display_id,
            "catalog_id": display_id,
            "name": hit.name,
            "description": hit.description,
            "tags": hit.tags,
            "author": author,
            "publisher": hit.owner,
            "category": "ClawHub",
            "homepage": homepage,
            "featured": hit.featured,
            "official": hit.official,
            "downloads": hit.downloads,
            "source": "clawhub",
            "source_revision": source_revision,
            "verified": verified,
            "signed": signed,
            "installable": installable,
            "unavailable_reason": unavailable_reason,
            "installed": installed.is_some(),
            "installed_memory_id": installed_memory_id,
            "installed_source_revision": installed_source_revision,
            "update_available": update_available,
        }));
    }

    let payload = json!({
        "catalog": catalog,
        "online": {
            "provider": "clawhub",
            "attempted": true,
            "ok": true,
            "cached": cache_hit,
            "query": normalized_q,
            "result_count": catalog.len(),
            "verified_count": verified_count,
            "retry_after": max_retry_after,
        }
    });
    Some(v4_conditional_read_response(
        method, headers, &payload, request_id,
    ))
}

struct CatalogArchiveInstallRequest {
    data_dir: PathBuf,
    owner_user_id: i64,
    scope: String,
    project_path: Option<String>,
    overwrite: bool,
    archive_bytes: Vec<u8>,
    catalog_id: String,
    prepare_catalog_id: Option<String>,
    subdir: Option<String>,
    expected_content_sha256: Option<String>,
    expected_file_manifest: Option<Map<String, Value>>,
    ignored_archive_paths: Vec<String>,
    source_revision: String,
    source_registry: String,
    source_url: String,
}

enum CatalogInstallFailure {
    Problem {
        status: StatusCode,
        code: &'static str,
        detail: String,
    },
    Internal(String),
}

fn ensure_contained_directory(base: &Path, target: &Path) -> Result<PathBuf, String> {
    let base_canon = fs::canonicalize(base)
        .map_err(|e| format!("Cannot resolve install base directory: {e}"))?;
    let rel = target
        .strip_prefix(base)
        .map_err(|_| "Skill destination escapes the install root".to_owned())?;
    let mut cursor = base_canon.clone();
    for component in rel.components() {
        cursor.push(component);
        match fs::create_dir(&cursor) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(format!("Cannot create skill directory: {err}")),
        }
        let meta = fs::symlink_metadata(&cursor)
            .map_err(|err| format!("Cannot stat skill directory: {err}"))?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err("Skill installation directory must not be a symlink".to_owned());
        }
    }
    let final_canon = fs::canonicalize(&cursor)
        .map_err(|err| format!("Cannot canonicalize skill directory: {err}"))?;
    if !final_canon.starts_with(&base_canon) {
        return Err("Skill destination escapes the install root".to_owned());
    }
    Ok(final_canon)
}

fn install_catalog_archive_blocking(
    req: CatalogArchiveInstallRequest,
) -> Result<Value, CatalogInstallFailure> {
    let target_root = if req.scope == "global" {
        fs::create_dir_all(&req.data_dir).map_err(|e| {
            CatalogInstallFailure::Internal(format!("Cannot create data directory: {e}"))
        })?;
        let desired = owner_global_skills_dir(&req.data_dir, req.owner_user_id);
        ensure_contained_directory(&req.data_dir, &desired)
            .map_err(CatalogInstallFailure::Internal)?
    } else {
        let Some(proj) = req.project_path.as_deref() else {
            return Err(CatalogInstallFailure::Problem {
                status: StatusCode::BAD_REQUEST,
                code: "bad_request",
                detail: "Select an existing absolute project directory".to_owned(),
            });
        };
        let proj_path = Path::new(proj);
        if !proj_path.is_absolute() || !proj_path.is_dir() {
            return Err(CatalogInstallFailure::Problem {
                status: StatusCode::BAD_REQUEST,
                code: "bad_request",
                detail: "Select an existing absolute project directory".to_owned(),
            });
        }
        let desired = proj_path.join(".tofu").join("skills");
        ensure_contained_directory(proj_path, &desired).map_err(|detail| {
            CatalogInstallFailure::Problem {
                status: StatusCode::BAD_REQUEST,
                code: "bad_request",
                detail,
            }
        })?
    };

    let lock_path = target_root.join(".install.lock");
    let lock_file = super::install_zip::open_install_lock_file(&lock_path)
        .map_err(|e| CatalogInstallFailure::Internal(format!("Cannot open install lock: {e}")))?;
    fs2::FileExt::lock_exclusive(&lock_file)
        .map_err(|e| CatalogInstallFailure::Internal(format!("Cannot lock install root: {e}")))?;

    let tmp = super::install_zip::create_private_staging_dir("tofu-skill-catalog-")
        .map_err(|e| CatalogInstallFailure::Internal(format!("Cannot create temp dir: {e}")))?;
    let archive_path = super::install_zip::write_private_archive(tmp.path(), &req.archive_bytes)
        .map_err(|e| CatalogInstallFailure::Internal(format!("Cannot write temp archive: {e}")))?;

    let mut prep_payload = Map::new();
    prep_payload.insert("scope".to_owned(), json!(req.scope));
    prep_payload.insert("source_kind".to_owned(), json!("bytes"));
    prep_payload.insert("source_path".to_owned(), json!(archive_path));
    prep_payload.insert(
        "extract_dir".to_owned(),
        json!(tmp.path().join("extracted")),
    );
    prep_payload.insert("max_bytes".to_owned(), json!(INSTALL_MAX_BYTES));
    if let Some(ref subdir) = req.subdir {
        prep_payload.insert("subdir".to_owned(), json!(subdir));
    }
    if let Some(ref sha) = req.expected_content_sha256 {
        prep_payload.insert("expected_content_sha256".to_owned(), json!(sha));
    }
    if let Some(ref manifest) = req.expected_file_manifest {
        prep_payload.insert(
            "expected_file_manifest".to_owned(),
            Value::Object(manifest.clone()),
        );
    }
    if !req.ignored_archive_paths.is_empty() {
        prep_payload.insert(
            "ignored_archive_paths".to_owned(),
            json!(req.ignored_archive_paths),
        );
    }
    let has_seal = req
        .expected_content_sha256
        .as_deref()
        .is_some_and(|s| !s.is_empty())
        || req
            .expected_file_manifest
            .as_ref()
            .is_some_and(|m| !m.is_empty());
    if has_seal {
        if let Some(ref prep_cid) = req.prepare_catalog_id {
            prep_payload.insert("catalog_id".to_owned(), json!(prep_cid));
        }
    }
    if !req.source_revision.is_empty() {
        prep_payload.insert("source_revision".to_owned(), json!(req.source_revision));
    }
    if !req.source_registry.is_empty() {
        prep_payload.insert("source_registry".to_owned(), json!(req.source_registry));
    }
    if req.source_url.starts_with("https://") {
        prep_payload.insert("source_url".to_owned(), json!(req.source_url));
    }

    let prepared = installer::op_install_prepare(&Value::Object(prep_payload)).map_err(|err| {
        let lower = err.message.to_ascii_lowercase();
        if lower.contains("digest mismatch")
            || (lower.contains("manifest") && lower.contains("does not match"))
        {
            CatalogInstallFailure::Problem {
                status: StatusCode::BAD_REQUEST,
                code: "integrity_mismatch",
                detail: err.0.message,
            }
        } else if err.error_type == "InstallerError" {
            CatalogInstallFailure::Problem {
                status: StatusCode::BAD_REQUEST,
                code: "invalid_package",
                detail: err.0.message,
            }
        } else {
            CatalogInstallFailure::Internal(err.0.message)
        }
    })?;

    let derived_skill_id = prepared
        .get("skill_id")
        .and_then(Value::as_str)
        .ok_or_else(|| CatalogInstallFailure::Internal("Installer returned no skill_id".into()))?;
    let content_sha256 = prepared
        .get("content_sha256")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    if !req.overwrite && target_root.join(derived_skill_id).exists() {
        return Err(CatalogInstallFailure::Problem {
            status: StatusCode::CONFLICT,
            code: "already_installed",
            detail: format!(
                "Skill '{derived_skill_id}' is already installed; set overwrite=true to replace it"
            ),
        });
    }

    let staged = installer::op_install_stage(&json!({
        "skill_root": prepared["skill_root"],
        "target_root": target_root,
        "skill_id": derived_skill_id,
        "content_sha256": content_sha256,
        "overwrite": req.overwrite,
        "catalog_id": req.catalog_id,
        "source_revision": req.source_revision,
        "source_registry": req.source_registry,
        "source_url": req.source_url,
        "owner_user_id": req.owner_user_id,
        "max_bytes": INSTALL_MAX_BYTES,
    }))
    .map_err(|err| {
        if err
            .message
            .to_ascii_lowercase()
            .contains("already installed")
        {
            CatalogInstallFailure::Problem {
                status: StatusCode::CONFLICT,
                code: "already_installed",
                detail: err.0.message,
            }
        } else if err.error_type == "InstallerError" {
            CatalogInstallFailure::Problem {
                status: StatusCode::BAD_REQUEST,
                code: "invalid_package",
                detail: err.0.message,
            }
        } else {
            CatalogInstallFailure::Internal(err.0.message)
        }
    })?;

    let target_id = staged
        .get("target_id")
        .and_then(Value::as_str)
        .ok_or_else(|| CatalogInstallFailure::Internal("Installer returned no target_id".into()))?;
    let target_str = staged
        .get("target")
        .and_then(Value::as_str)
        .ok_or_else(|| CatalogInstallFailure::Internal("Installer returned no target".into()))?;
    let stage_str = staged
        .get("stage")
        .and_then(Value::as_str)
        .ok_or_else(|| CatalogInstallFailure::Internal("Installer returned no stage".into()))?;
    let backup_str = staged
        .get("backup")
        .and_then(Value::as_str)
        .ok_or_else(|| CatalogInstallFailure::Internal("Installer returned no backup".into()))?;
    let replaced = staged
        .get("replaced")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let swap_payload = json!({
        "stage": stage_str,
        "target": target_str,
        "backup": backup_str,
        "replaced": replaced,
    });
    if let Err(err) = installer::op_install_swap(&swap_payload) {
        let _ = fs::remove_dir_all(stage_str);
        return Err(CatalogInstallFailure::Internal(err.0.message));
    }

    let target_path = Path::new(target_str);
    let SkillReadOutcome::Ok(mut memory) = read_skill_package_record(
        &req.data_dir,
        &target_path.join("SKILL.md"),
        &req.scope,
        target_path,
        target_id,
        req.owner_user_id,
    ) else {
        let _ = installer::op_install_rollback(&json!({
            "target": target_str,
            "backup": backup_str,
            "replaced": replaced,
        }));
        return Err(CatalogInstallFailure::Internal(
            "Installed skill could not be read back; rolled back".to_owned(),
        ));
    };

    let hints = installer::detect_install_hints(target_path);
    if replaced {
        let backup_path = Path::new(backup_str);
        if backup_path.exists() {
            let _ = fs::remove_dir_all(backup_path);
        }
    }

    memory.remove("filepath");
    memory.remove("package_dir");
    Ok(json!({
        "memory": sort_json_value(&Value::Object(memory)),
        "replaced": replaced,
        "install_hints": hints,
        "catalog_id": req.catalog_id,
        "source_revision": req.source_revision,
        "source_registry": req.source_registry,
        "source_url": req.source_url,
        "content_sha256": content_sha256,
        "scripts_executed": false,
    }))
}

pub(super) async fn handle_catalog_install(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_user_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["overwrite", "scope", "skill_id", "source_revision"]),
    ) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let skill_id = value_as_py_str(parsed.get("skill_id")).trim().to_owned();
    if skill_id.is_empty() {
        return Some(v4_bad_request(
            method,
            "skill_id is required",
            path,
            request_id,
        ));
    }
    let source_revision = value_as_py_str(parsed.get("source_revision"))
        .trim()
        .to_owned();
    if source_revision.chars().count() > 128 {
        return Some(v4_bad_request(
            method,
            "source_revision exceeds 128 characters",
            path,
            request_id,
        ));
    }
    let overwrite = parsed.get("overwrite").is_some_and(py_truthy);
    let scope_raw = value_as_py_str(parsed.get("scope"))
        .trim()
        .to_ascii_lowercase();
    let scope = if scope_raw.is_empty() {
        "global".to_owned()
    } else {
        scope_raw
    };
    if !matches!(scope.as_str(), "project" | "global") {
        return Some(v4_bad_request(
            method,
            &format!("Invalid scope: {scope}"),
            path,
            request_id,
        ));
    }
    let project_path = if scope == "project" {
        let proj = decode_proxy_path_arg(query, "project_path").unwrap_or_default();
        let is_valid_dir = !proj.is_empty()
            && Path::new(&proj).is_absolute()
            && tokio::fs::metadata(&proj)
                .await
                .is_ok_and(|meta| meta.is_dir());
        if !is_valid_dir {
            return Some(v4_bad_request(
                method,
                "Select an existing absolute project directory",
                path,
                request_id,
            ));
        }
        Some(proj)
    } else {
        None
    };

    let install_req = if !is_clawhub_skill_id(&skill_id) {
        // Branch A — Sealed curated catalog.
        let Some(entry) = sealed_catalog()
            .into_iter()
            .find(|e| e.get("id").and_then(Value::as_str) == Some(skill_id.as_str()))
        else {
            return Some(v4_problem_with_code(
                method,
                StatusCode::NOT_FOUND,
                "unknown_skill",
                &format!("Unknown catalog skill: {skill_id}"),
                path,
                request_id,
            ));
        };
        if !entry
            .get("installable")
            .and_then(Value::as_bool)
            .unwrap_or(true)
        {
            let reason = entry
                .get("unavailable_reason")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("This catalog skill is not installable.");
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "catalog_entry_unavailable",
                reason,
                path,
                request_id,
            ));
        }
        let download_url = entry
            .get("download_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let expected_sha256 = entry
            .get("content_sha256")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let entry_revision = entry
            .get("source_revision")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !download_url.starts_with("https://codeload.github.com/")
            || !approved_https_url(&download_url, CODELOAD_ALLOWED_HOSTS)
            || !hex_40_re().is_match(&entry_revision)
            || !hex_64_re().is_match(&expected_sha256)
            || !download_url.contains(&entry_revision)
        {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "invalid_catalog_seal",
                &format!("Skill '{skill_id}' has an invalid immutable catalog seal"),
                path,
                request_id,
            ));
        }
        if !source_revision.is_empty() && source_revision != entry_revision {
            return Some(v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "catalog_revision_changed",
                "The catalog entry changed after discovery; search again before installing it.",
                path,
                request_id,
            ));
        }

        let resp = match http_client::request_bytes(
            "GET",
            &download_url,
            &[],
            None,
            CATALOG_DOWNLOAD_TIMEOUT_SECS,
            true,
            CATALOG_DOWNLOAD_MAX_BYTES,
        )
        .await
        {
            Ok(r) => r,
            Err(err) => {
                let status = if err.timed_out {
                    StatusCode::GATEWAY_TIMEOUT
                } else {
                    StatusCode::BAD_GATEWAY
                };
                return Some(v4_problem_with_code(
                    method,
                    status,
                    "download_failed",
                    &err.detail,
                    path,
                    request_id,
                ));
            }
        };
        if !(200..300).contains(&resp.status) {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_GATEWAY,
                "download_failed",
                &format!("Failed to download catalog archive (HTTP {})", resp.status),
                path,
                request_id,
            ));
        }

        let subdir = entry
            .get("subdir")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let homepage = entry
            .get("homepage")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        CatalogArchiveInstallRequest {
            data_dir: routes.data_dir(),
            owner_user_id,
            scope,
            project_path,
            overwrite,
            archive_bytes: resp.body,
            catalog_id: skill_id.clone(),
            prepare_catalog_id: Some(skill_id),
            subdir,
            expected_content_sha256: Some(expected_sha256),
            expected_file_manifest: None,
            ignored_archive_paths: Vec::new(),
            source_revision: entry_revision,
            source_registry: "curated".to_owned(),
            source_url: homepage,
        }
    } else {
        // Branch B — ClawHub verified online install.
        if !online_catalog_enabled() {
            return Some(v4_problem_with_code(
                method,
                StatusCode::FORBIDDEN,
                "online_disabled",
                "Online skill catalog is disabled.",
                path,
                request_id,
            ));
        }
        let Some((owner, slug)) = parse_clawhub_skill_id(&skill_id) else {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "invalid_clawhub_id",
                "Invalid ClawHub skill_id; expected clawhub:{owner}/{slug}",
                path,
                request_id,
            ));
        };
        if source_revision.is_empty() || !clawhub_version_re().is_match(&source_revision) {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "online_revision_required",
                "An exact source_revision is required for ClawHub skill installs.",
                path,
                request_id,
            ));
        }

        // Fresh (non-cached) verify call; fail closed unless clean pass.
        let (envelope, _meta) =
            match fetch_clawhub_verify_envelope(&owner, &slug, Some(&source_revision)).await {
                Ok(pair) => pair,
                Err(fail) => {
                    return Some(v4_problem_with_code(
                        method,
                        fail.status,
                        &fail.code,
                        &fail.detail,
                        path,
                        request_id,
                    ));
                }
            };

        let (expected_manifest, hosted_ignored, page_url) =
            match extract_clawhub_manifest(&envelope) {
                Ok(v) => v,
                Err(fail) => {
                    return Some(v4_problem_with_code(
                        method,
                        fail.status,
                        &fail.code,
                        &fail.detail,
                        path,
                        request_id,
                    ));
                }
            };

        let download_url = format!(
            "{CLAWHUB_BASE_URL}/api/v1/download?slug={}&version={}",
            percent_encode_component(&slug),
            percent_encode_component(&source_revision),
        );
        let dl_headers = [
            (
                "Accept".to_owned(),
                "application/zip, application/json".to_owned(),
            ),
            ("User-Agent".to_owned(), "tofu-front-host".to_owned()),
        ];
        let dl_resp = match http_client::request_bytes(
            "GET",
            &download_url,
            &dl_headers,
            None,
            CATALOG_DOWNLOAD_TIMEOUT_SECS,
            true,
            CATALOG_DOWNLOAD_MAX_BYTES,
        )
        .await
        {
            Ok(r) => r,
            Err(err) => {
                let fail = map_outbound_err(err);
                return Some(v4_problem_with_code(
                    method,
                    fail.status,
                    &fail.code,
                    &fail.detail,
                    path,
                    request_id,
                ));
            }
        };
        if let Err(fail) = map_clawhub_http_status(dl_resp.status, &dl_resp.headers) {
            return Some(v4_problem_with_code(
                method,
                fail.status,
                &fail.code,
                &fail.detail,
                path,
                request_id,
            ));
        }

        let content_type = dl_resp
            .headers
            .get("content-type")
            .map(|s| {
                s.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
            })
            .unwrap_or_default();
        let is_zip = dl_resp.body.starts_with(b"PK\x03\x04")
            || matches!(
                content_type.as_str(),
                "application/zip" | "application/x-zip-compressed"
            );

        let (archive_bytes, subdir, ignored_archive_paths) = if is_zip {
            (dl_resp.body, None, hosted_ignored)
        } else {
            let descriptor: Value = match serde_json::from_slice::<Value>(&dl_resp.body) {
                Ok(v) if v.is_object() => v,
                _ => {
                    return Some(v4_problem_with_code(
                        method,
                        StatusCode::BAD_GATEWAY,
                        "online_download_invalid",
                        "ClawHub download was neither a zip archive nor a valid source handoff.",
                        path,
                        request_id,
                    ));
                }
            };
            let (handoff_url, handoff_subdir) = match validate_clawhub_github_handoff(&descriptor) {
                Ok(v) => v,
                Err(fail) => {
                    return Some(v4_problem_with_code(
                        method,
                        fail.status,
                        &fail.code,
                        &fail.detail,
                        path,
                        request_id,
                    ));
                }
            };
            let handoff_resp = match http_client::request_bytes(
                "GET",
                &handoff_url,
                &[],
                None,
                CATALOG_DOWNLOAD_TIMEOUT_SECS,
                true,
                CATALOG_DOWNLOAD_MAX_BYTES,
            )
            .await
            {
                Ok(r) => r,
                Err(err) => {
                    let fail = map_outbound_err(err);
                    return Some(v4_problem_with_code(
                        method,
                        fail.status,
                        &fail.code,
                        &fail.detail,
                        path,
                        request_id,
                    ));
                }
            };
            if !(200..300).contains(&handoff_resp.status) {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::BAD_GATEWAY,
                    "download_failed",
                    &format!(
                        "Failed to download ClawHub GitHub archive (HTTP {})",
                        handoff_resp.status
                    ),
                    path,
                    request_id,
                ));
            }
            (handoff_resp.body, Some(handoff_subdir), Vec::new())
        };

        let display_catalog_id = format!("clawhub:{owner}/{slug}");
        let prepare_catalog_id = format!("clawhub.{owner}.{slug}");
        let resolved_url = if !page_url.is_empty() {
            page_url
        } else {
            format!("{CLAWHUB_BASE_URL}/{owner}/{slug}")
        };
        CatalogArchiveInstallRequest {
            data_dir: routes.data_dir(),
            owner_user_id,
            scope,
            project_path,
            overwrite,
            archive_bytes,
            catalog_id: display_catalog_id,
            prepare_catalog_id: Some(prepare_catalog_id),
            subdir,
            expected_content_sha256: None,
            expected_file_manifest: expected_manifest,
            ignored_archive_paths,
            source_revision,
            source_registry: "clawhub".to_owned(),
            source_url: resolved_url,
        }
    };

    match crate::spawn_blocking(move || install_catalog_archive_blocking(install_req)).await {
        Ok(Ok(payload)) => Some(v4_json_response(
            method,
            StatusCode::CREATED,
            &payload,
            request_id,
        )),
        Ok(Err(CatalogInstallFailure::Problem {
            status,
            code,
            detail,
        })) => Some(v4_problem_with_code(
            method, status, code, &detail, path, request_id,
        )),
        Ok(Err(CatalogInstallFailure::Internal(detail))) => {
            Some(v4_internal_error(method, &detail, path, request_id))
        }
        Err(_) => Some(v4_internal_error(
            method,
            "Failed to install skill package",
            path,
            request_id,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn online_catalog_opt_out_env_values() {
        assert!(env_disables_online(Some("0")));
        assert!(env_disables_online(Some(" 0 ")));
        assert!(env_disables_online(Some("false")));
        assert!(env_disables_online(Some("FALSE")));
        assert!(env_disables_online(Some("no")));
        assert!(env_disables_online(Some("off")));
        assert!(!env_disables_online(Some("1")));
        assert!(!env_disables_online(Some("true")));
        assert!(!env_disables_online(Some("")));
        assert!(!env_disables_online(None));

        let previous = std::env::var("TOFU_SKILLS_ONLINE_CATALOG").ok();
        std::env::set_var("TOFU_SKILLS_ONLINE_CATALOG", "0");
        assert!(!online_catalog_enabled());
        let disabled = online_disabled_search_payload("pdf");
        assert_eq!(disabled["catalog"], json!([]));
        assert_eq!(disabled["online"]["ok"], json!(false));
        assert_eq!(disabled["online"]["error"], json!("online_disabled"));
        match previous {
            Some(val) => std::env::set_var("TOFU_SKILLS_ONLINE_CATALOG", val),
            None => std::env::remove_var("TOFU_SKILLS_ONLINE_CATALOG"),
        }
    }

    #[test]
    fn clawhub_id_parsing_and_validation() {
        assert_eq!(
            parse_clawhub_skill_id("clawhub:alice/my-skill"),
            Some(("alice".to_owned(), "my-skill".to_owned()))
        );
        assert_eq!(
            parse_clawhub_skill_id("clawhub:Alice/Demo_1"),
            Some(("alice".to_owned(), "demo_1".to_owned()))
        );
        assert_eq!(
            parse_clawhub_skill_id("clawhub.alice.demo"),
            Some(("alice".to_owned(), "demo".to_owned()))
        );
        assert_eq!(parse_clawhub_skill_id("clawhub:"), None);
        assert_eq!(parse_clawhub_skill_id("clawhub:alice"), None);
        assert_eq!(parse_clawhub_skill_id("clawhub:alice/"), None);
        assert_eq!(parse_clawhub_skill_id("clawhub:/demo"), None);
        assert_eq!(parse_clawhub_skill_id("clawhub:alice/a/b"), None);
        assert_eq!(parse_clawhub_skill_id("clawhub:../demo"), None);
        assert_eq!(parse_clawhub_skill_id("clawhub:alice/../demo"), None);
        assert_eq!(parse_clawhub_skill_id("clawhub:-bad/demo"), None);
        assert_eq!(parse_clawhub_skill_id("skill-creator"), None);
        assert!(is_clawhub_skill_id("clawhub:alice/demo"));
        assert!(!is_clawhub_skill_id("skill-creator"));
    }

    #[test]
    fn clawhub_verify_envelope_fails_closed_unless_clean_pass() {
        let valid = json!({
            "ok": true,
            "decision": "pass",
            "publisherHandle": "alice",
            "slug": "demo",
            "version": "1.2.3",
            "security": { "status": "clean", "passed": true },
            "pageUrl": "https://clawhub.ai/alice/demo",
        });
        let meta = validate_clawhub_verify_envelope(&valid, "alice", "demo", Some("1.2.3"))
            .expect("valid clean pass");
        assert_eq!(meta.version, "1.2.3");
        assert_eq!(meta.homepage, "https://clawhub.ai/alice/demo");

        // Wrong version rejected
        assert!(validate_clawhub_verify_envelope(&valid, "alice", "demo", Some("9.9.9")).is_err());
        // Non-clean security rejected
        let dirty = json!({
            "ok": true,
            "decision": "pass",
            "publisherHandle": "alice",
            "slug": "demo",
            "version": "1.2.3",
            "security": { "status": "flagged" },
        });
        assert!(validate_clawhub_verify_envelope(&dirty, "alice", "demo", Some("1.2.3")).is_err());
        // Non-pass decision rejected
        let denied = json!({
            "ok": true,
            "decision": "deny",
            "publisherHandle": "alice",
            "slug": "demo",
            "version": "1.2.3",
            "security": { "status": "clean" },
        });
        assert!(validate_clawhub_verify_envelope(&denied, "alice", "demo", Some("1.2.3")).is_err());
    }

    #[test]
    fn bounded_ttl_cache_evicts_by_capacity_and_expiry() {
        let mut cache = BoundedTtlCache::new(Duration::from_secs(60), 2);
        let t0 = Instant::now();
        cache.insert("a", 1, t0);
        cache.insert("b", 2, t0);
        assert_eq!(cache.get(&"a", t0 + Duration::from_secs(10)), Some(1));
        cache.insert("c", 3, t0 + Duration::from_secs(10));
        // "b" was LRU and evicted; "a" and "c" remain.
        assert_eq!(cache.get(&"b", t0 + Duration::from_secs(10)), None);
        assert_eq!(cache.get(&"a", t0 + Duration::from_secs(10)), Some(1));
        assert_eq!(cache.get(&"c", t0 + Duration::from_secs(10)), Some(3));
        // Expired after TTL
        assert_eq!(cache.get(&"a", t0 + Duration::from_secs(60)), None);
    }

    #[test]
    fn clawhub_retry_after_parses_rfc9110_and_clamps() {
        assert_eq!(parse_retry_after(None), None);
        assert_eq!(parse_retry_after(Some("0")), Some(1));
        assert_eq!(parse_retry_after(Some("45")), Some(45));
        assert_eq!(parse_retry_after(Some("                  15")), Some(15));
        assert_eq!(parse_retry_after(Some("1.5")), Some(2));
        assert_eq!(parse_retry_after(Some("99999")), Some(3_600));
        assert_eq!(parse_retry_after(Some(&u64::MAX.to_string())), Some(3_600));
        assert_eq!(parse_retry_after(Some("99999999999999999999")), Some(3_600));
        assert_eq!(
            parse_retry_after(Some("Wed, 21 Oct 2099 07:28:00 GMT")),
            Some(3_600)
        );
        let base_secs =
            crate::static_http::parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT").unwrap() as u64;
        let base_ms = base_secs * 1_000;
        assert_eq!(
            parse_retry_after_at(Some("Sun, 06 Nov 1994 08:50:22 GMT"), base_ms),
            Some(45)
        );
        assert_eq!(
            parse_retry_after_at(Some("Sun, 06 Nov 1994 08:50:22 UTC"), base_ms),
            Some(45)
        );
        assert_eq!(
            parse_retry_after_at(Some("Sun, 06 Nov 1994 08:49:00 GMT"), base_ms),
            Some(1)
        );
        assert_eq!(
            parse_retry_after_at(Some("Sun, 06 Nov 1994 08:49:37 GMT"), base_ms - 1_500),
            Some(2)
        );
        assert_eq!(
            parse_retry_after_at(Some("Sun, 06 Nov 1994 11:00:00 GMT"), base_ms),
            Some(3_600)
        );
        for invalid in ["", "   ", "-5", "NaN", "inf", "garbage"] {
            assert_eq!(
                parse_retry_after(Some(invalid)),
                None,
                "expected None for Retry-After={invalid:?}"
            );
        }
    }

    fn dummy_catalog_install_request(
        data_dir: &Path,
        project_dir: &Path,
    ) -> CatalogArchiveInstallRequest {
        CatalogArchiveInstallRequest {
            data_dir: data_dir.to_path_buf(),
            owner_user_id: 1,
            scope: "project".to_owned(),
            project_path: Some(project_dir.to_string_lossy().into_owned()),
            overwrite: false,
            archive_bytes: b"not-a-zip".to_vec(),
            catalog_id: "demo-skill".to_owned(),
            prepare_catalog_id: None,
            subdir: None,
            expected_content_sha256: None,
            expected_file_manifest: None,
            ignored_archive_paths: Vec::new(),
            source_revision: "rev1".to_owned(),
            source_registry: "clawhub".to_owned(),
            source_url: "https://clawhub.ai/demo".to_owned(),
        }
    }

    #[test]
    fn catalog_install_lock_rejects_symlinks_and_uses_0600_and_private_staging() {
        let data = tempfile::tempdir().expect("data dir");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            // Live symlink at .install.lock must be rejected without touching its target.
            let proj_live = tempfile::tempdir().expect("proj live");
            let skills_live = proj_live.path().join(".tofu").join("skills");
            fs::create_dir_all(&skills_live).expect("mkdir skills");
            let target = data.path().join("outside.txt");
            fs::write(&target, b"keep").expect("write target");
            std::os::unix::fs::symlink(&target, skills_live.join(".install.lock"))
                .expect("symlink live");
            let res = install_catalog_archive_blocking(dummy_catalog_install_request(
                data.path(),
                proj_live.path(),
            ));
            assert!(
                matches!(res, Err(CatalogInstallFailure::Internal(ref msg)) if msg.contains("Cannot open install lock")),
                "expected lock-open rejection for live symlink, got {:?}",
                res.is_ok()
            );
            assert_eq!(fs::read(&target).expect("read target"), b"keep");

            // Dangling symlink at .install.lock must be rejected without creating target.
            let proj_dangling = tempfile::tempdir().expect("proj dangling");
            let skills_dangling = proj_dangling.path().join(".tofu").join("skills");
            fs::create_dir_all(&skills_dangling).expect("mkdir skills");
            let missing = data.path().join("must-not-exist");
            std::os::unix::fs::symlink(&missing, skills_dangling.join(".install.lock"))
                .expect("symlink dangling");
            let res = install_catalog_archive_blocking(dummy_catalog_install_request(
                data.path(),
                proj_dangling.path(),
            ));
            assert!(
                matches!(res, Err(CatalogInstallFailure::Internal(ref msg)) if msg.contains("Cannot open install lock")),
                "expected lock-open rejection for dangling symlink, got {:?}",
                res.is_ok()
            );
            assert!(
                !missing.exists(),
                "dangling symlink target must not be created"
            );

            // Clean install root creates .install.lock with mode 0o600.
            let proj_clean = tempfile::tempdir().expect("proj clean");
            let _ = install_catalog_archive_blocking(dummy_catalog_install_request(
                data.path(),
                proj_clean.path(),
            ));
            let lock_path = proj_clean
                .path()
                .join(".tofu")
                .join("skills")
                .join(".install.lock");
            let mode = fs::symlink_metadata(&lock_path)
                .expect("stat created lock")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "catalog .install.lock must be 0o600");

            // Staging directory and source.zip created with 0o700 and 0o600.
            let stage =
                super::super::install_zip::create_private_staging_dir("tofu-skill-catalog-")
                    .expect("catalog staging dir");
            let stage_name = stage
                .path()
                .file_name()
                .and_then(|n| n.to_str())
                .expect("utf-8 stage name");
            assert!(stage_name.starts_with("tofu-skill-catalog-"));
            let dir_mode = fs::symlink_metadata(stage.path())
                .expect("stat stage dir")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700, "catalog staging dir must be 0o700");
            let archive =
                super::super::install_zip::write_private_archive(stage.path(), b"PK\x03\x04")
                    .expect("write catalog archive");
            let file_mode = fs::symlink_metadata(&archive)
                .expect("stat catalog archive")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600, "catalog source.zip must be 0o600");
        }
    }
}
