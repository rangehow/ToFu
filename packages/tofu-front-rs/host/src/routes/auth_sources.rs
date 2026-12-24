//! Native Rust handlers for authenticated-fetch source management
//! (mirrors `packages/tofu-front-rs/host/src/routes` + `packages/tofu-front-rs/host/src/routes/auth_sources.rs`):
//! - `GET` / `HEAD` `/api/v4/auth-sources`
//! - `POST` `/api/v4/auth-sources`
//! - `DELETE` `/api/v4/auth-sources/{domain}`
//! - `POST` `/api/v4/auth-sources/{domain}/toggle`
//! - `GET` / `HEAD` `/api/v4/auth-sources/{domain}/live-session` (idle fast-path
//!   when no recent browser-extension poll is active; live browser bridge falls
//!   through to Python).

use crate::auth::AuthContext;
use crate::routes::database_panel::read_regular_nofollow_to_string_bounded;
use crate::routes::site_packs::pack_auth_catalog_async;
use crate::routes::{
    now_seconds, parse_json_body, percent_decode_segment, require_owner_id,
    update_json_file_atomic, v4_bad_request, v4_conditional_read_response, v4_internal_error,
    v4_json_response, v4_not_found, v4_unauthorized, JsonFileError, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;

const STORE_VERSION: i64 = 1;
const VALID_STRATEGIES: &[&str] = &["browser_first", "cookies_replay", "public"];
const VALID_IMPORTANCE: &[&str] = &["required", "recommended", "optional"];
const UPSERT_EXACT_FIELDS: &[&str] = &[
    "access_strategy",
    "aliases",
    "cookie_fields",
    "cookie_header",
    "domain",
    "enabled",
    "fields",
    "label",
    "login_url",
    "proxy",
];

// TODO(enterprise): scope auth_sources.json per owner/tenant instead of a host-global config file.
fn store_path(routes: &NativeRoutes) -> PathBuf {
    routes.config_dir().join("auth_sources.json")
}

fn normalize_domain(value: &str) -> String {
    let trimmed = value.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return String::new();
    }
    let host_part = if let Some((_, rest)) = trimmed.split_once("://") {
        rest
    } else {
        trimmed.as_str()
    };
    let netloc = host_part.split('/').next().unwrap_or("");
    let no_user = netloc.rsplit('@').next().unwrap_or(netloc);
    let bare = no_user.split(':').next().unwrap_or(no_user).trim();
    bare.strip_prefix("www.").unwrap_or(bare).to_owned()
}

fn proxy_hostname(proxy: &str) -> String {
    if proxy.is_empty() {
        return String::new();
    }
    if let Ok(parsed) = url::Url::parse(proxy) {
        if let Some(host) = parsed.host_str() {
            if !host.is_empty() {
                return host.to_owned();
            }
        }
    }
    "(set)".to_owned()
}

async fn load_legacy_knowledge_domains_async(config_dir: PathBuf) -> HashSet<String> {
    let path = config_dir.join("site_knowledge.json");
    let Ok(Ok(text)) = crate::spawn_blocking(move || {
        read_regular_nofollow_to_string_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES)
    })
    .await
    else {
        return HashSet::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&text) else {
        return HashSet::new();
    };
    let mut out = HashSet::new();
    let sites = val
        .as_object()
        .and_then(|o| o.get("sites"))
        .and_then(Value::as_object);
    if let Some(map) = sites {
        for (domain, entry) in map {
            if entry.is_object() {
                out.insert(normalize_domain(domain));
            }
        }
    }
    out
}

async fn read_merged_rows_async(
    path: PathBuf,
    catalog: &[Map<String, Value>],
) -> Vec<Map<String, Value>> {
    let mut rows: Vec<Map<String, Value>> = Vec::new();
    if let Ok(Ok(text)) = crate::spawn_blocking(move || {
        read_regular_nofollow_to_string_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES)
    })
    .await
    {
        if let Ok(Value::Object(store)) = serde_json::from_str::<Value>(&text) {
            if let Some(arr) = store.get("sources").and_then(Value::as_array) {
                for item in arr {
                    if let Some(obj) = item.as_object() {
                        if obj
                            .get("domain")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty())
                        {
                            rows.push(obj.clone());
                        }
                    }
                }
            }
        }
    }
    let known: HashSet<String> = rows
        .iter()
        .filter_map(|r| r.get("domain").and_then(Value::as_str).map(str::to_owned))
        .collect();
    for spec in catalog {
        let dom = spec
            .get("domain")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if dom.is_empty() || known.contains(&dom) {
            continue;
        }
        let mut row = Map::new();
        row.insert("domain".to_owned(), Value::String(dom.clone()));
        row.insert(
            "label".to_owned(),
            spec.get("label")
                .cloned()
                .unwrap_or_else(|| Value::String(dom)),
        );
        row.insert(
            "aliases".to_owned(),
            spec.get("aliases")
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new())),
        );
        row.insert("enabled".to_owned(), Value::Bool(false));
        row.insert("cookies".to_owned(), Value::Array(Vec::new()));
        row.insert("proxy".to_owned(), Value::String(String::new()));
        row.insert("updated_at".to_owned(), Value::from(0.0));
        rows.push(row);
    }
    rows
}

fn find_spec(
    domain: &str,
    catalog: &[Map<String, Value>],
    rows: &[Map<String, Value>],
) -> Map<String, Value> {
    let dom = normalize_domain(domain);
    for d in catalog {
        if d.get("domain").and_then(Value::as_str) == Some(dom.as_str()) {
            return d.clone();
        }
    }
    for r in rows {
        if r.get("domain").and_then(Value::as_str) == Some(dom.as_str()) {
            let has_login = r
                .get("login_url")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            let has_fields = r
                .get("fields")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            if has_login || has_fields {
                let mut spec = Map::new();
                spec.insert("domain".to_owned(), Value::String(dom.clone()));
                spec.insert(
                    "label".to_owned(),
                    Value::String(
                        r.get("label")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .unwrap_or(&dom)
                            .to_owned(),
                    ),
                );
                spec.insert(
                    "aliases".to_owned(),
                    r.get("aliases")
                        .cloned()
                        .unwrap_or_else(|| Value::Array(Vec::new())),
                );
                spec.insert(
                    "access_strategy".to_owned(),
                    Value::String(
                        r.get("access_strategy")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("browser_first")
                            .to_owned(),
                    ),
                );
                spec.insert(
                    "login_url".to_owned(),
                    Value::String(
                        r.get("login_url")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                    ),
                );
                spec.insert(
                    "fields".to_owned(),
                    r.get("fields")
                        .cloned()
                        .unwrap_or_else(|| Value::Array(Vec::new())),
                );
                return spec;
            }
        }
    }
    Map::new()
}

fn redact_row(
    row: &Map<String, Value>,
    catalog: &[Map<String, Value>],
    all_rows: &[Map<String, Value>],
) -> Map<String, Value> {
    let mut out = row.clone();
    let cookies = out
        .get("cookies")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    out.insert("cookie_count".to_owned(), Value::from(cookies.len() as i64));
    out.insert("has_cookies".to_owned(), Value::Bool(!cookies.is_empty()));
    out.remove("cookies");

    let domain = out
        .get("domain")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let spec = find_spec(&domain, catalog, all_rows);
    let cur_strat = out
        .get("access_strategy")
        .and_then(Value::as_str)
        .unwrap_or("");
    if cur_strat.is_empty() {
        let strat = spec
            .get("access_strategy")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("browser_first");
        out.insert(
            "access_strategy".to_owned(),
            Value::String(strat.to_owned()),
        );
    }
    out.insert("knowledge".to_owned(), json!({ "pinned": false }));

    let proxy = out
        .get("proxy")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    out.insert("has_proxy".to_owned(), Value::Bool(!proxy.is_empty()));
    out.insert(
        "proxy_hint".to_owned(),
        Value::String(proxy_hostname(&proxy)),
    );
    out.remove("proxy");

    out.insert(
        "login_url".to_owned(),
        Value::String(
            spec.get("login_url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        ),
    );
    out.insert(
        "fields".to_owned(),
        spec.get("fields")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new())),
    );
    out.insert(
        "risk_note_key".to_owned(),
        Value::String(
            spec.get("risk_note_key")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        ),
    );
    out
}

fn cookies_from_fields(fields: &Map<String, Value>, domain: &str) -> Vec<Value> {
    let dom = normalize_domain(domain);
    let mut out = Vec::new();
    for (raw_name, raw_val) in fields {
        let name = raw_name.trim();
        if name.is_empty() {
            continue;
        }
        let (value, c_dom, c_path, secure) = if let Some(obj) = raw_val.as_object() {
            let v = match obj.get("value") {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(s)) => s.trim().to_owned(),
                Some(other) => other.to_string().trim().to_owned(),
            };
            let cd = obj
                .get("domain")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| dom.clone());
            let cp = obj
                .get("path")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "/".to_owned());
            let sec = obj.get("secure").and_then(Value::as_bool);
            (v, cd, cp, sec)
        } else {
            let v = match raw_val {
                Value::Null => String::new(),
                Value::String(s) => s.trim().to_owned(),
                other => other.to_string().trim().to_owned(),
            };
            (v, dom.clone(), "/".to_owned(), None)
        };
        if value.is_empty() {
            continue;
        }
        let mut entry = Map::new();
        entry.insert("name".to_owned(), Value::String(name.to_owned()));
        entry.insert("value".to_owned(), Value::String(value));
        entry.insert("domain".to_owned(), Value::String(c_dom));
        entry.insert("path".to_owned(), Value::String(c_path));
        if let Some(sec) = secure {
            entry.insert("secure".to_owned(), Value::Bool(sec));
        }
        out.push(Value::Object(entry));
    }
    out
}

fn parse_cookie_header(raw: &str, domain: &str) -> Vec<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let dom = normalize_domain(domain);
    let body = if trimmed
        .as_bytes()
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"cookie:"))
    {
        trimmed[7..].trim()
    } else {
        trimmed
    };
    let mut out = Vec::new();
    for pair in body.split(';') {
        let pair = pair.trim();
        let Some((raw_name, raw_val)) = pair.split_once('=') else {
            continue;
        };
        let name = raw_name.trim();
        let value = raw_val.trim();
        if name.is_empty() {
            continue;
        }
        out.push(json!({
            "name": name,
            "value": value,
            "domain": dom,
            "path": "/",
        }));
    }
    out
}

fn missing_required_fields(cookies: &[Value], spec_fields: &[Value]) -> Vec<String> {
    let present: HashSet<String> = cookies
        .iter()
        .filter_map(Value::as_object)
        .filter(|c| {
            c.get("value")
                .and_then(Value::as_str)
                .is_some_and(|v| !v.trim().is_empty())
        })
        .filter_map(|c| {
            c.get("name")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_owned())
        })
        .collect();
    let mut missing = Vec::new();
    for f in spec_fields.iter().filter_map(Value::as_object) {
        if f.get("importance").and_then(Value::as_str) == Some("required") {
            if let Some(name) = f.get("name").and_then(Value::as_str) {
                if !present.contains(name) {
                    missing.push(name.to_owned());
                }
            }
        }
    }
    missing
}

pub fn claims_mutation(method: &Method, path: &str) -> bool {
    if *method == Method::POST && path == "/api/v4/auth-sources" {
        return true;
    }
    if let Some(rest) = path.strip_prefix("/api/v4/auth-sources/") {
        if *method == Method::DELETE && !rest.is_empty() && !rest.contains('/') {
            return true;
        }
        if *method == Method::POST {
            if let Some(dom) = rest.strip_suffix("/toggle") {
                return !dom.is_empty() && !dom.contains('/');
            }
            if let Some(dom) = rest.strip_suffix("/login") {
                return !dom.is_empty() && !dom.contains('/');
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
    // GET /api/v4/auth-sources
    if path == "/api/v4/auth-sources" && matches!(method, &Method::GET | &Method::HEAD) {
        if require_owner_id(principal).is_none() {
            return Some(v4_unauthorized(method, path, request_id));
        }
        let Some(catalog) = pack_auth_catalog_async(routes).await else {
            return Some(v4_internal_error(
                method,
                "Failed to load site packs",
                path,
                request_id,
            ));
        };
        let mut rows = read_merged_rows_async(store_path(routes), &catalog).await;
        rows.sort_by(|a, b| {
            let a_en = a.get("enabled").and_then(Value::as_bool).unwrap_or(false);
            let b_en = b.get("enabled").and_then(Value::as_bool).unwrap_or(false);
            let a_lbl = a
                .get("label")
                .or_else(|| a.get("domain"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let b_lbl = b
                .get("label")
                .or_else(|| b.get("domain"))
                .and_then(Value::as_str)
                .unwrap_or("");
            (!a_en).cmp(&(!b_en)).then_with(|| a_lbl.cmp(b_lbl))
        });
        let knowledge_domains = load_legacy_knowledge_domains_async(routes.config_dir()).await;
        let projected: Vec<Value> = rows
            .iter()
            .map(|r| {
                let mut red = redact_row(r, &catalog, &rows);
                if let Some(dom) = red.get("domain").and_then(Value::as_str) {
                    if knowledge_domains.contains(dom) {
                        if let Some(Value::Object(k)) = red.get_mut("knowledge") {
                            k.insert("migration_required".to_owned(), Value::Bool(true));
                        }
                    }
                }
                Value::Object(red)
            })
            .collect();
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({ "sources": projected }),
            request_id,
        ));
    }

    // GET /api/v4/auth-sources/{domain}/live-session
    if matches!(method, &Method::GET | &Method::HEAD) {
        if let Some(rest) = path.strip_prefix("/api/v4/auth-sources/") {
            if let Some(raw_dom) = rest.strip_suffix("/live-session") {
                if !raw_dom.is_empty() && !raw_dom.contains('/') {
                    let domain = normalize_domain(&percent_decode_segment(raw_dom)?);
                    let Some(owner) =
                        require_owner_id(principal).and_then(|id| u64::try_from(id).ok())
                    else {
                        return Some(v4_unauthorized(method, path, request_id));
                    };
                    let Some(catalog) = pack_auth_catalog_async(routes).await else {
                        return Some(v4_internal_error(
                            method,
                            "Failed to load site packs",
                            path,
                            request_id,
                        ));
                    };
                    let rows = read_merged_rows_async(store_path(routes), &catalog).await;
                    let spec = find_spec(&domain, &catalog, &rows);
                    let fields: Vec<_> = spec
                        .get("fields")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|field| {
                            let importance = field["importance"].as_str()?;
                            let name = field["name"].as_str()?;
                            matches!(importance, "required" | "recommended")
                                .then_some((name, importance == "required"))
                        })
                        .collect();
                    let presence = if let (Some(bridge), false) =
                        (routes.browser_bridge.clone(), domain.is_empty())
                    {
                        let request = tofu_browser::bridge::CookiePresenceRequest {
                            domain,
                            names: fields.iter().map(|(name, _)| (*name).to_owned()).collect(),
                            client_id: crate::routes::query_param(query, "clientId"),
                        };
                        match crate::spawn_blocking(move || bridge.cookie_presence(owner, request))
                            .await
                        {
                            Ok(Ok(presence)) => presence,
                            Ok(Err(tofu_browser::bridge::PollError::Invalid)) => {
                                return Some(v4_bad_request(
                                    method,
                                    "Invalid browser session probe",
                                    path,
                                    request_id,
                                ));
                            }
                            _ => {
                                return Some(crate::routes::v4_problem_with_code(
                                    method,
                                    StatusCode::SERVICE_UNAVAILABLE,
                                    "browser_bridge_unavailable",
                                    "The browser bridge owner is unavailable",
                                    path,
                                    request_id,
                                ))
                            }
                        }
                    } else {
                        tofu_browser::bridge::CookiePresence::default()
                    };
                    let mut matched = Vec::new();
                    let mut missing = Vec::new();
                    if presence.extension {
                        for (name, required) in &fields {
                            if presence
                                .matched
                                .iter()
                                .any(|observed| observed.as_str() == *name)
                            {
                                matched.push(*name);
                            } else if *required {
                                missing.push(*name);
                            }
                        }
                    }
                    return Some(v4_conditional_read_response(
                        method,
                        headers,
                        &json!({
                            "extension": presence.extension,
                            "live_session": if fields.is_empty() { presence.has_cookies } else { !matched.is_empty() },
                            "matched": matched,
                            "missing_required": missing,
                        }),
                        request_id,
                    ));
                }
            }
        }
    }

    // POST /api/v4/auth-sources
    if path == "/api/v4/auth-sources" && *method == Method::POST {
        if require_owner_id(principal).is_none() {
            return Some(v4_unauthorized(method, path, request_id));
        }
        let data = match parse_json_body(body, headers, false, false, Some(UPSERT_EXACT_FIELDS)) {
            Ok(m) => m,
            Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
        };
        let raw_domain = data
            .get("domain")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if raw_domain.is_empty() {
            return Some(v4_bad_request(
                method,
                "domain is required",
                path,
                request_id,
            ));
        }
        let dom = normalize_domain(&raw_domain);
        if dom.is_empty() {
            return Some(v4_bad_request(
                method,
                "domain is required",
                path,
                request_id,
            ));
        }

        if let Some(cf) = data.get("cookie_fields") {
            if !cf.is_null() && !cf.is_object() {
                return Some(v4_bad_request(
                    method,
                    "cookie_fields must be an object",
                    path,
                    request_id,
                ));
            }
        }
        let access_strategy = match data.get("access_strategy") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if VALID_STRATEGIES.contains(&s.as_str()) => Some(s.clone()),
            _ => {
                return Some(v4_bad_request(
                    method,
                    "access_strategy must be one of ('browser_first', 'cookies_replay', 'public')",
                    path,
                    request_id,
                ));
            }
        };

        let normalized_fields: Option<Vec<Value>> = match data.get("fields") {
            None | Some(Value::Null) => None,
            Some(Value::Array(arr)) => {
                let mut out = Vec::with_capacity(arr.len());
                let mut seen = BTreeSet::new();
                for item in arr {
                    let Some(obj) = item.as_object() else {
                        return Some(v4_bad_request(
                            method,
                            "each cookie field must be an object",
                            path,
                            request_id,
                        ));
                    };
                    let name = obj
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_owned();
                    let importance = obj
                        .get("importance")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_owned();
                    if name.is_empty() || name.chars().count() > 128 {
                        return Some(v4_bad_request(
                            method,
                            "cookie field name is required (max 128 chars)",
                            path,
                            request_id,
                        ));
                    }
                    if !VALID_IMPORTANCE.contains(&importance.as_str()) {
                        return Some(v4_bad_request(
                            method,
                            &format!(
                                "cookie field '{name}': importance must be one of ('required', 'recommended', 'optional')"
                            ),
                            path,
                            request_id,
                        ));
                    }
                    if !seen.insert(name.clone()) {
                        return Some(v4_bad_request(
                            method,
                            &format!("duplicate cookie field: '{name}'"),
                            path,
                            request_id,
                        ));
                    }
                    out.push(json!({ "name": name, "importance": importance }));
                }
                Some(out)
            }
            _ => {
                return Some(v4_bad_request(
                    method,
                    "fields must be a list of declarations",
                    path,
                    request_id,
                ));
            }
        };

        let parsed_cookies: Option<Vec<Value>> =
            if let Some(Value::Object(cf)) = data.get("cookie_fields") {
                Some(cookies_from_fields(cf, &dom))
            } else if let Some(Value::String(ch)) = data.get("cookie_header") {
                Some(parse_cookie_header(ch, &dom))
            } else {
                None
            };

        let Some(catalog) = pack_auth_catalog_async(routes).await else {
            return Some(v4_internal_error(
                method,
                "Failed to load site packs",
                path,
                request_id,
            ));
        };
        let existing_rows = read_merged_rows_async(store_path(routes), &catalog).await;
        if let Some(ref cookies) = parsed_cookies {
            if !cookies.is_empty() {
                let spec_fields: Vec<Value> = normalized_fields.clone().unwrap_or_else(|| {
                    find_spec(&dom, &catalog, &existing_rows)
                        .get("fields")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default()
                });
                let missing = missing_required_fields(cookies, &spec_fields);
                if !missing.is_empty() {
                    return Some(v4_bad_request(
                        method,
                        &format!("missing required cookie(s): {}", missing.join(", ")),
                        path,
                        request_id,
                    ));
                }
            }
        }

        let spath = store_path(routes);
        let catalog_clone = catalog.clone();
        let dom_clone = dom.clone();
        type UpsertResult =
            Result<(Option<Value>, (Map<String, Value>, Vec<Map<String, Value>>)), String>;
        let res = crate::spawn_blocking(move || {
            update_json_file_atomic(
                &spath,
                json!({ "version": STORE_VERSION, "sources": [] }),
                false,
                move |current| -> UpsertResult {
                let mut rows: Vec<Map<String, Value>> = current
                    .as_object()
                    .and_then(|o| o.get("sources"))
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_object)
                            .filter(|r| {
                                r.get("domain")
                                    .and_then(Value::as_str)
                                    .is_some_and(|s| !s.is_empty())
                            })
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();

                // Merge catalog defaults into rows so persisted file matches Python.
                let known: HashSet<String> = rows
                    .iter()
                    .filter_map(|r| r.get("domain").and_then(Value::as_str).map(str::to_owned))
                    .collect();
                for spec in &catalog_clone {
                    let d = spec.get("domain").and_then(Value::as_str).unwrap_or("");
                    if !d.is_empty() && !known.contains(d) {
                        rows.push(
                            json!({
                                "domain": d,
                                "label": spec.get("label").and_then(Value::as_str).unwrap_or(d),
                                "aliases": spec.get("aliases").cloned().unwrap_or_else(|| json!([])),
                                "enabled": false,
                                "cookies": [],
                                "proxy": "",
                                "updated_at": 0.0,
                            })
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                        );
                    }
                }

                let idx = match rows.iter().position(|r| {
                    r.get("domain").and_then(Value::as_str) == Some(dom_clone.as_str())
                }) {
                    Some(i) => i,
                    None => {
                        rows.push(
                            json!({
                                "domain": dom_clone,
                                "label": dom_clone,
                                "aliases": [],
                                "enabled": false,
                                "cookies": [],
                                "proxy": "",
                                "updated_at": 0.0,
                            })
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                        );
                        rows.len() - 1
                    }
                };

                {
                    let row = &mut rows[idx];
                    if let Some(val) = data.get("label").filter(|v| !v.is_null()) {
                        let s = val.as_str().unwrap_or("").trim();
                        let clipped: String = s.chars().take(80).collect();
                        row.insert(
                            "label".to_owned(),
                            Value::String(if clipped.is_empty() {
                                dom_clone.clone()
                            } else {
                                clipped
                            }),
                        );
                    }
                    if let Some(Value::Array(aliases)) = data.get("aliases") {
                        let cleaned: Vec<Value> = aliases
                            .iter()
                            .filter_map(Value::as_str)
                            .map(normalize_domain)
                            .filter(|s| !s.is_empty())
                            .map(Value::String)
                            .collect();
                        row.insert("aliases".to_owned(), Value::Array(cleaned));
                    }
                    if let Some(cookies) = parsed_cookies {
                        row.insert("cookies".to_owned(), Value::Array(cookies));
                    }
                    if let Some(val) = data.get("proxy").filter(|v| !v.is_null()) {
                        let p = match val {
                            Value::String(s) => s.trim().to_owned(),
                            other => other.to_string().trim().to_owned(),
                        };
                        row.insert("proxy".to_owned(), Value::String(p));
                    }
                    if let Some(strat) = access_strategy {
                        row.insert("access_strategy".to_owned(), Value::String(strat));
                    }
                    if let Some(val) = data.get("login_url").filter(|v| !v.is_null()) {
                        let s = match val {
                            Value::String(s) => s.trim().to_owned(),
                            other => other.to_string().trim().to_owned(),
                        };
                        let clipped: String = s.chars().take(2048).collect();
                        row.insert("login_url".to_owned(), Value::String(clipped));
                    }
                    if let Some(fields) = normalized_fields {
                        row.insert("fields".to_owned(), Value::Array(fields));
                    }
                    if let Some(val) = data.get("enabled").filter(|v| !v.is_null()) {
                        let b = match val {
                            Value::Bool(b) => *b,
                            Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
                            Value::String(s) => !s.is_empty(),
                            _ => true,
                        };
                        row.insert("enabled".to_owned(), Value::Bool(b));
                    }
                    row.insert("updated_at".to_owned(), Value::from(now_seconds()));
                }

                let snapshot = rows[idx].clone();
                let next = json!({
                    "version": STORE_VERSION,
                    "sources": rows.iter().cloned().map(Value::Object).collect::<Vec<_>>(),
                });
                Ok((Some(next), (snapshot, rows)))
            },
        )
        })
        .await;

        match res {
            Ok(Ok((snapshot, all_rows))) => {
                let redacted = redact_row(&snapshot, &catalog, &all_rows);
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({ "source": Value::Object(redacted) }),
                    request_id,
                ));
            }
            Ok(Err(JsonFileError::Mutator(msg))) => {
                return Some(v4_bad_request(method, &msg, path, request_id));
            }
            Ok(Err(_)) | Err(_) => {
                return Some(v4_internal_error(
                    method,
                    "Failed to persist auth source",
                    path,
                    request_id,
                ));
            }
        }
    }

    // POST /api/v4/auth-sources/{domain}/toggle
    if *method == Method::POST {
        if let Some(rest) = path.strip_prefix("/api/v4/auth-sources/") {
            if let Some(raw_dom) = rest.strip_suffix("/toggle") {
                if !raw_dom.is_empty() && !raw_dom.contains('/') {
                    if require_owner_id(principal).is_none() {
                        return Some(v4_unauthorized(method, path, request_id));
                    }
                    let domain = percent_decode_segment(raw_dom)?;
                    let data =
                        match parse_json_body(body, headers, false, false, Some(&["enabled"])) {
                            Ok(m) => m,
                            Err(msg) => {
                                return Some(v4_bad_request(method, &msg, path, request_id))
                            }
                        };
                    let enabled = match data.get("enabled") {
                        None => true,
                        Some(Value::Bool(b)) => *b,
                        Some(Value::Null) => false,
                        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
                        Some(Value::String(s)) => !s.is_empty(),
                        Some(_) => true,
                    };
                    let dom = normalize_domain(&domain);
                    let Some(catalog) = pack_auth_catalog_async(routes).await else {
                        return Some(v4_internal_error(
                            method,
                            "Failed to load site packs",
                            path,
                            request_id,
                        ));
                    };
                    let spath = store_path(routes);
                    let res = crate::spawn_blocking(move || {
                        update_json_file_atomic(
                            &spath,
                            json!({ "version": STORE_VERSION, "sources": [] }),
                            false,
                            move |current| -> Result<(Option<Value>, bool), String> {
                            let mut rows: Vec<Map<String, Value>> = current
                                .as_object()
                                .and_then(|o| o.get("sources"))
                                .and_then(Value::as_array)
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(Value::as_object)
                                        .filter(|r| {
                                            r.get("domain")
                                                .and_then(Value::as_str)
                                                .is_some_and(|s| !s.is_empty())
                                        })
                                        .cloned()
                                        .collect()
                                })
                                .unwrap_or_default();
                            let known: HashSet<String> = rows
                                .iter()
                                .filter_map(|r| {
                                    r.get("domain").and_then(Value::as_str).map(str::to_owned)
                                })
                                .collect();
                            for spec in &catalog {
                                let d = spec.get("domain").and_then(Value::as_str).unwrap_or("");
                                if !d.is_empty() && !known.contains(d) {
                                    rows.push(
                                        json!({
                                            "domain": d,
                                            "label": spec.get("label").and_then(Value::as_str).unwrap_or(d),
                                            "aliases": spec.get("aliases").cloned().unwrap_or_else(|| json!([])),
                                            "enabled": false,
                                            "cookies": [],
                                            "proxy": "",
                                            "updated_at": 0.0,
                                        })
                                        .as_object()
                                        .cloned()
                                        .unwrap_or_default(),
                                    );
                                }
                            }
                            let Some(row) = rows.iter_mut().find(|r| {
                                r.get("domain").and_then(Value::as_str) == Some(dom.as_str())
                            }) else {
                                return Ok((None, false));
                            };
                            row.insert("enabled".to_owned(), Value::Bool(enabled));
                            row.insert("updated_at".to_owned(), Value::from(now_seconds()));
                            let next = json!({
                                "version": STORE_VERSION,
                                "sources": rows.into_iter().map(Value::Object).collect::<Vec<_>>(),
                            });
                            Ok((Some(next), true))
                        },
                    )
                    })
                    .await;
                    match res {
                        Ok(Ok(true)) => {
                            return Some(v4_json_response(
                                method,
                                StatusCode::OK,
                                &json!({ "domain": domain, "enabled": enabled }),
                                request_id,
                            ));
                        }
                        Ok(Ok(false)) => {
                            return Some(v4_not_found(
                                method,
                                &format!("Unknown source: {domain}"),
                                path,
                                request_id,
                            ));
                        }
                        Ok(Err(_)) | Err(_) => {
                            return Some(v4_internal_error(
                                method,
                                "Failed to toggle auth source",
                                path,
                                request_id,
                            ));
                        }
                    }
                }
            }
        }
    }

    // DELETE /api/v4/auth-sources/{domain}
    if *method == Method::DELETE {
        if let Some(raw_dom) = path.strip_prefix("/api/v4/auth-sources/") {
            if !raw_dom.is_empty() && !raw_dom.contains('/') {
                if require_owner_id(principal).is_none() {
                    return Some(v4_unauthorized(method, path, request_id));
                }
                let domain = percent_decode_segment(raw_dom)?;
                let dom = normalize_domain(&domain);
                let Some(catalog) = pack_auth_catalog_async(routes).await else {
                    return Some(v4_internal_error(
                        method,
                        "Failed to load site packs",
                        path,
                        request_id,
                    ));
                };
                let spath = store_path(routes);
                let res = crate::spawn_blocking(move || {
                    update_json_file_atomic(
                        &spath,
                        json!({ "version": STORE_VERSION, "sources": [] }),
                        false,
                        move |current| -> Result<(Option<Value>, bool), String> {
                        let mut rows: Vec<Map<String, Value>> = current
                            .as_object()
                            .and_then(|o| o.get("sources"))
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_object)
                                    .filter(|r| {
                                        r.get("domain")
                                            .and_then(Value::as_str)
                                            .is_some_and(|s| !s.is_empty())
                                    })
                                    .cloned()
                                    .collect()
                            })
                            .unwrap_or_default();
                        let known: HashSet<String> = rows
                            .iter()
                            .filter_map(|r| {
                                r.get("domain").and_then(Value::as_str).map(str::to_owned)
                            })
                            .collect();
                        for spec in &catalog {
                            let d = spec.get("domain").and_then(Value::as_str).unwrap_or("");
                            if !d.is_empty() && !known.contains(d) {
                                rows.push(
                                    json!({
                                        "domain": d,
                                        "label": spec.get("label").and_then(Value::as_str).unwrap_or(d),
                                        "aliases": spec.get("aliases").cloned().unwrap_or_else(|| json!([])),
                                        "enabled": false,
                                        "cookies": [],
                                        "proxy": "",
                                        "updated_at": 0.0,
                                    })
                                    .as_object()
                                    .cloned()
                                    .unwrap_or_default(),
                                );
                            }
                        }
                        let default_spec = catalog.iter().find(|s| {
                            s.get("domain").and_then(Value::as_str) == Some(dom.as_str())
                        });
                        let Some(idx) = rows.iter().position(|r| {
                            r.get("domain").and_then(Value::as_str) == Some(dom.as_str())
                        }) else {
                            return Ok((None, false));
                        };
                        if let Some(spec) = default_spec {
                            let row = &mut rows[idx];
                            row.insert("enabled".to_owned(), Value::Bool(false));
                            row.insert("cookies".to_owned(), Value::Array(Vec::new()));
                            row.insert("proxy".to_owned(), Value::String(String::new()));
                            row.insert(
                                "label".to_owned(),
                                Value::String(
                                    spec.get("label")
                                        .and_then(Value::as_str)
                                        .unwrap_or(&dom)
                                        .to_owned(),
                                ),
                            );
                            row.insert(
                                "aliases".to_owned(),
                                spec.get("aliases")
                                    .cloned()
                                    .unwrap_or_else(|| Value::Array(Vec::new())),
                            );
                            row.insert(
                                "access_strategy".to_owned(),
                                Value::String(
                                    spec.get("access_strategy")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or("browser_first")
                                        .to_owned(),
                                ),
                            );
                            row.insert("updated_at".to_owned(), Value::from(now_seconds()));
                        } else {
                            rows.remove(idx);
                        }
                        let next = json!({
                            "version": STORE_VERSION,
                            "sources": rows.into_iter().map(Value::Object).collect::<Vec<_>>(),
                        });
                        Ok((Some(next), true))
                    },
                )
                })
                .await;
                match res {
                    Ok(Ok(true)) => {
                        return Some(v4_json_response(
                            method,
                            StatusCode::OK,
                            &json!({ "domain": domain }),
                            request_id,
                        ));
                    }
                    Ok(Ok(false)) => {
                        return Some(v4_not_found(
                            method,
                            &format!("Unknown source: {domain}"),
                            path,
                            request_id,
                        ));
                    }
                    Ok(Err(_)) | Err(_) => {
                        return Some(v4_internal_error(
                            method,
                            "Failed to delete auth source",
                            path,
                            request_id,
                        ));
                    }
                }
            }
        }
    }

    // POST /api/v4/auth-sources/{domain}/login
    if *method == Method::POST {
        if let Some(rest) = path.strip_prefix("/api/v4/auth-sources/") {
            if let Some(raw_dom) = rest.strip_suffix("/login") {
                if !raw_dom.is_empty() && !raw_dom.contains('/') {
                    let Some(owner) =
                        require_owner_id(principal).and_then(|id| u64::try_from(id).ok())
                    else {
                        return Some(v4_unauthorized(method, path, request_id));
                    };
                    let decoded = percent_decode_segment(raw_dom).unwrap_or_default();
                    let domain = normalize_domain(&decoded);
                    if domain.is_empty() {
                        return Some(v4_bad_request(
                            method,
                            "domain is required",
                            path,
                            request_id,
                        ));
                    }
                    let obj = if body.is_empty() {
                        Map::new()
                    } else {
                        match parse_json_body(body, headers, true, false, None) {
                            Ok(m) => m,
                            Err(msg) => {
                                return Some(v4_bad_request(method, &msg, path, request_id))
                            }
                        }
                    };
                    if let Some(t) = obj.get("timeout") {
                        let valid_timeout = t.as_i64().is_some_and(|v| (5..=1800).contains(&v))
                            || t.as_f64()
                                .is_some_and(|v| v.is_finite() && (5.0..=1800.0).contains(&v));
                        if !valid_timeout {
                            return Some(v4_bad_request(
                                method,
                                "timeout must be between 5 and 1800 seconds",
                                path,
                                request_id,
                            ));
                        }
                    }
                    let requested_client = obj
                        .get("clientId")
                        .or_else(|| obj.get("client_id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .or_else(|| {
                            crate::routes::query_param(query, "clientId")
                                .map(|s| s.trim().to_owned())
                                .filter(|s| !s.is_empty())
                        });
                    let Some(catalog) = pack_auth_catalog_async(routes).await else {
                        return Some(v4_internal_error(
                            method,
                            "Failed to load site packs",
                            path,
                            request_id,
                        ));
                    };
                    let rows = read_merged_rows_async(store_path(routes), &catalog).await;
                    let spec = find_spec(&domain, &catalog, &rows);
                    let login_url = obj
                        .get("login_url")
                        .or_else(|| obj.get("url"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            spec.get("login_url")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                        })
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("https://{domain}/"));
                    let fields: Vec<(String, bool)> = spec
                        .get("fields")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|field| {
                            let importance = field["importance"].as_str()?;
                            let name = field["name"].as_str()?;
                            matches!(importance, "required" | "recommended")
                                .then_some((name.to_owned(), importance == "required"))
                        })
                        .collect();

                    if let Some(bridge) = routes.browser_bridge().cloned() {
                        let bridge_for_status = std::sync::Arc::clone(&bridge);
                        let live_status =
                            crate::spawn_blocking(move || bridge_for_status.status(owner))
                                .await
                                .ok()
                                .and_then(Result::ok);
                        if let Some(status) = live_status {
                            let clients = status["clients"].as_array().cloned().unwrap_or_default();
                            let selected = if clients.is_empty() {
                                None
                            } else if let Some(ref cid) = requested_client {
                                let Some(selected) = clients.iter().find(|c| {
                                    c.get("client_id").and_then(Value::as_str) == Some(cid.as_str())
                                }) else {
                                    return Some(v4_bad_request(
                                        method,
                                        "clientId is not connected for this user",
                                        path,
                                        request_id,
                                    ));
                                };
                                Some(selected)
                            } else {
                                clients.iter().max_by(|left, right| {
                                    left["lastPoll"]
                                        .as_f64()
                                        .unwrap_or(0.0)
                                        .total_cmp(&right["lastPoll"].as_f64().unwrap_or(0.0))
                                })
                            };
                            if let Some(selected) = selected {
                                let client_id = selected
                                    .get("client_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                let profile = selected
                                    .get("profile")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                let probe_req = tofu_browser::bridge::CookiePresenceRequest {
                                    domain: domain.clone(),
                                    names: fields.iter().map(|(n, _)| n.clone()).collect(),
                                    client_id: (!client_id.is_empty()).then_some(client_id.clone()),
                                };
                                let probe_res = crate::spawn_blocking(move || {
                                    bridge.cookie_presence(owner, probe_req)
                                })
                                .await;
                                let presence = match probe_res {
                                    Ok(Ok(p)) => {
                                        crate::routes::browser::record_browser_command(owner, 1);
                                        p
                                    }
                                    Ok(Err(tofu_browser::bridge::PollError::Invalid)) => {
                                        return Some(v4_bad_request(
                                            method,
                                            "Invalid browser login session probe",
                                            path,
                                            request_id,
                                        ));
                                    }
                                    _ => {
                                        crate::routes::browser::record_browser_fallback(
                                            owner,
                                            &domain,
                                            false,
                                            "browser_bridge_unavailable",
                                        );
                                        return Some(crate::routes::v4_problem_with_code(
                                            method,
                                            StatusCode::SERVICE_UNAVAILABLE,
                                            "unavailable",
                                            &format!(
                                                "Browser extension session probe failed for {domain}"
                                            ),
                                            path,
                                            request_id,
                                        ));
                                    }
                                };
                                let mut matched = Vec::new();
                                let mut missing = Vec::new();
                                for (name, required) in &fields {
                                    if presence.matched.iter().any(|m| m == name) {
                                        matched.push(name.clone());
                                    } else if *required {
                                        missing.push(name.clone());
                                    }
                                }
                                let live_session = if fields.is_empty() {
                                    presence.has_cookies
                                } else {
                                    !matched.is_empty() && missing.is_empty()
                                };
                                if live_session {
                                    let file = store_path(routes);
                                    let dom_save = domain.clone();
                                    let login_save = login_url.clone();
                                    let now = now_seconds();
                                    let _ = crate::spawn_blocking(move || {
                                        update_json_file_atomic(
                                            &file,
                                            json!({ "version": STORE_VERSION, "sources": [] }),
                                            true,
                                            |current| -> Result<(Option<Value>, ()), String> {
                                                let mut root = match current {
                                                    Value::Object(m) => m,
                                                    _ => Map::new(),
                                                };
                                                root.insert(
                                                    "version".to_owned(),
                                                    Value::from(STORE_VERSION),
                                                );
                                                let mut sources = root
                                                    .get("sources")
                                                    .and_then(Value::as_array)
                                                    .cloned()
                                                    .unwrap_or_default();
                                                let mut found = false;
                                                for item in &mut sources {
                                                    if item
                                                        .get("domain")
                                                        .and_then(Value::as_str)
                                                        .is_some_and(|d| d == dom_save)
                                                    {
                                                        if let Some(m) = item.as_object_mut() {
                                                            m.insert(
                                                                "enabled".to_owned(),
                                                                Value::Bool(true),
                                                            );
                                                            m.entry("access_strategy".to_owned())
                                                                .or_insert_with(|| {
                                                                    Value::String(
                                                                        "browser_first".to_owned(),
                                                                    )
                                                                });
                                                            m.insert(
                                                                "updated_at".to_owned(),
                                                                json!(now),
                                                            );
                                                        }
                                                        found = true;
                                                        break;
                                                    }
                                                }
                                                if !found {
                                                    sources.push(json!({
                                                        "domain": dom_save,
                                                        "label": dom_save,
                                                        "aliases": [],
                                                        "enabled": true,
                                                        "access_strategy": "browser_first",
                                                        "login_url": login_save,
                                                        "cookies": [],
                                                        "proxy": "",
                                                        "updated_at": now,
                                                    }));
                                                }
                                                root.insert(
                                                    "sources".to_owned(),
                                                    Value::Array(sources),
                                                );
                                                Ok((Some(Value::Object(root)), ()))
                                            },
                                        )
                                    })
                                    .await;
                                }
                                return Some(v4_json_response(
                                    method,
                                    StatusCode::OK,
                                    &json!({
                                        "ok": true,
                                        "domain": domain,
                                        "login_url": login_url,
                                        "client_id": client_id,
                                        "profile": profile,
                                        "extension": presence.extension,
                                        "live_session": live_session,
                                        "matched": matched,
                                        "missing_required": missing,
                                        "status": if live_session { "authenticated" } else { "awaiting_login" },
                                        "mode": "browser_extension",
                                    }),
                                    request_id,
                                ));
                            }
                        }
                    }

                    let has_display = std::env::var("DISPLAY")
                        .ok()
                        .is_some_and(|s| !s.trim().is_empty())
                        || std::env::var("WAYLAND_DISPLAY")
                            .ok()
                            .is_some_and(|s| !s.trim().is_empty());
                    let detail = if has_display {
                        format!(
                            "Interactive browser login for {domain} requires the ToFu Browser Extension live session"
                        )
                    } else {
                        format!(
                            "Headless server cannot open interactive browser login for {domain}; use the ToFu Browser Extension or paste cookies"
                        )
                    };
                    crate::routes::browser::record_browser_fallback(owner, &domain, false, &detail);
                    return Some(crate::routes::v4_problem_with_code(
                        method,
                        StatusCode::SERVICE_UNAVAILABLE,
                        "unavailable",
                        &detail,
                        path,
                        request_id,
                    ));
                }
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cookie_header_handles_multibyte_chinese_text() {
        assert!(parse_cookie_header("测试测试", "example.com").is_empty());
        let parsed = parse_cookie_header("Cookie: sid=测试值; theme=暗黑", "example.com");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0]["name"], "sid");
        assert_eq!(parsed[0]["value"], "测试值");
        assert_eq!(parsed[1]["name"], "theme");
        assert_eq!(parsed[1]["value"], "暗黑");
    }

    #[tokio::test]
    async fn list_auth_sources_requires_owner_id() {
        struct EmptyStore;
        impl crate::routes::ApiStoragePort for EmptyStore {
            fn query(
                &self,
                _op: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, crate::routes::RouteStorageError> {
                Ok(Value::Null)
            }
            fn command(
                &self,
                _op: &str,
                _payload: &Map<String, Value>,
                _cid: Option<&str>,
            ) -> Result<Value, crate::routes::RouteStorageError> {
                Ok(Value::Null)
            }
        }
        let routes = NativeRoutes::with_store(std::sync::Arc::new(EmptyStore));
        let resp = handle(
            &routes,
            &Method::GET,
            "/api/v4/auth-sources",
            None,
            &HeaderMap::new(),
            b"",
            None,
            "req-anon",
        )
        .await
        .expect("route matched");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn mutations_require_owner_id() {
        struct EmptyStore;
        impl crate::routes::ApiStoragePort for EmptyStore {
            fn query(
                &self,
                _op: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, crate::routes::RouteStorageError> {
                Ok(Value::Null)
            }
            fn command(
                &self,
                _op: &str,
                _payload: &Map<String, Value>,
                _cid: Option<&str>,
            ) -> Result<Value, crate::routes::RouteStorageError> {
                Ok(Value::Null)
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let routes =
            NativeRoutes::with_store(std::sync::Arc::new(EmptyStore)).with_data_dir(tmp.path());
        let ownerless_admin = AuthContext {
            key_id: "k-admin".to_owned(),
            name: "admin-no-owner".to_owned(),
            scopes: BTreeSet::from(["admin".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: None,
            account_user_id: String::new(),
            tenant_id: None,
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );

        for principal in [None, Some(&ownerless_admin)] {
            for (method, path, body) in [
                (
                    Method::POST,
                    "/api/v4/auth-sources",
                    br#"{"domain":"example.org"}"#.as_slice(),
                ),
                (
                    Method::POST,
                    "/api/v4/auth-sources/example.org/toggle",
                    br#"{"enabled":false}"#.as_slice(),
                ),
                (
                    Method::DELETE,
                    "/api/v4/auth-sources/example.org",
                    b"".as_slice(),
                ),
            ] {
                let resp = handle(
                    &routes,
                    &method,
                    path,
                    None,
                    &headers,
                    body,
                    principal,
                    "req-no-owner",
                )
                .await
                .expect("route matched");
                assert_eq!(
                    resp.status(),
                    StatusCode::UNAUTHORIZED,
                    "{method} {path} principal_some={} must return 401",
                    principal.is_some()
                );
            }
        }
    }

    #[tokio::test]
    async fn bounded_nofollow_auth_sources_readers_reject_symlink_fifo_and_oversized() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("config");
        std::fs::create_dir_all(&cfg).unwrap();
        let knowledge_path = cfg.join("site_knowledge.json");
        let store_file = cfg.join("auth_sources.json");

        assert!(load_legacy_knowledge_domains_async(cfg.clone())
            .await
            .is_empty());
        assert!(read_merged_rows_async(store_file.clone(), &[])
            .await
            .is_empty());

        let valid_knowledge = r#"{"sites":{"www.example.org":{"notes":"ok"}}}"#;
        std::fs::write(&knowledge_path, valid_knowledge).unwrap();
        assert!(load_legacy_knowledge_domains_async(cfg.clone())
            .await
            .contains("example.org"));

        let valid_store = r#"{"version":1,"sources":[{"domain":"example.com","enabled":true}]}"#;
        std::fs::write(&store_file, valid_store).unwrap();
        assert_eq!(
            read_merged_rows_async(store_file.clone(), &[]).await.len(),
            1
        );

        let mut oversized_k = valid_knowledge.as_bytes().to_vec();
        oversized_k.resize(crate::MAX_NATIVE_JSON_BODY_BYTES + 1, b' ');
        std::fs::write(&knowledge_path, &oversized_k).unwrap();
        assert!(
            load_legacy_knowledge_domains_async(cfg.clone())
                .await
                .is_empty(),
            "oversized site_knowledge.json must be rejected"
        );
        std::fs::remove_file(&knowledge_path).unwrap();

        let mut oversized_s = valid_store.as_bytes().to_vec();
        oversized_s.resize(crate::MAX_NATIVE_JSON_BODY_BYTES + 1, b' ');
        std::fs::write(&store_file, &oversized_s).unwrap();
        assert!(
            read_merged_rows_async(store_file.clone(), &[])
                .await
                .is_empty(),
            "oversized auth_sources.json must be rejected"
        );
        std::fs::remove_file(&store_file).unwrap();

        #[cfg(unix)]
        {
            use rustix::fs::{open, Mode, OFlags};
            use std::time::Duration;

            let outside_k = tmp.path().join("outside-knowledge.json");
            std::fs::write(&outside_k, valid_knowledge).unwrap();
            std::os::unix::fs::symlink(&outside_k, &knowledge_path).unwrap();
            assert!(
                load_legacy_knowledge_domains_async(cfg.clone())
                    .await
                    .is_empty(),
                "symlink site_knowledge.json must be rejected"
            );
            std::fs::remove_file(&knowledge_path).unwrap();

            let outside_s = tmp.path().join("outside-sources.json");
            std::fs::write(&outside_s, valid_store).unwrap();
            std::os::unix::fs::symlink(&outside_s, &store_file).unwrap();
            assert!(
                read_merged_rows_async(store_file.clone(), &[])
                    .await
                    .is_empty(),
                "symlink auth_sources.json must be rejected"
            );
            std::fs::remove_file(&store_file).unwrap();

            let status = std::process::Command::new("mkfifo")
                .arg(&knowledge_path)
                .status()
                .unwrap();
            assert!(status.success());
            let cfg_bg = cfg.clone();
            let task = tokio::spawn(async move {
                load_legacy_knowledge_domains_async(cfg_bg).await.is_empty()
            });
            match tokio::time::timeout(Duration::from_secs(1), task).await {
                Ok(Ok(empty)) => assert!(empty, "FIFO site_knowledge.json must be rejected"),
                Ok(Err(e)) => panic!("knowledge FIFO task panicked: {e}"),
                Err(_) => {
                    let _ = open(
                        &knowledge_path,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    );
                    panic!("load_legacy_knowledge_domains_async blocked on FIFO");
                }
            }

            let status = std::process::Command::new("mkfifo")
                .arg(&store_file)
                .status()
                .unwrap();
            assert!(status.success());
            let store_bg = store_file.clone();
            let task =
                tokio::spawn(async move { read_merged_rows_async(store_bg, &[]).await.is_empty() });
            match tokio::time::timeout(Duration::from_secs(1), task).await {
                Ok(Ok(empty)) => assert!(empty, "FIFO auth_sources.json must be rejected"),
                Ok(Err(e)) => panic!("auth_sources FIFO task panicked: {e}"),
                Err(_) => {
                    let _ = open(
                        &store_file,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    );
                    panic!("read_merged_rows_async blocked on FIFO");
                }
            }
        }
    }
}
