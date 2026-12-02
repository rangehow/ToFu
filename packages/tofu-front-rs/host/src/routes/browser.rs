//! Native Rust handlers for per-user browser domain access policy
//! (mirrors `routes/api_v1/browser.py` + `lib/browser/access.py`):
//! - `GET` / `HEAD` `/api/v4/browser/access`
//! - `PUT` `/api/v4/browser/access` (falls through to Python whenever `grant`
//!   is present or `write_grants` introduces a new grant identity that must be
//!   validated against Python's live `get_connected_clients` registry).
//!
//! Intentionally kept proxied to Python:
//! - `/api/v4/browser/{status,clients,credit-hub-quota,adapters,test,open-extensions}`
//!   (live browser extension bridge queues and local Chromium launch).

use crate::auth::AuthContext;
use crate::routes::{
    now_seconds, parse_json_body, require_owner_id, update_json_file_atomic, v4_bad_request,
    v4_conditional_read_response, v4_internal_error, v4_json_response, v4_unauthorized,
    JsonFileError, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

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
    *method == Method::PUT && path == ACCESS_PATH
}

fn store_path(routes: &NativeRoutes) -> PathBuf {
    routes.config_dir().join("browser_access.json")
}

/// Mirror `lib/browser/access.py:normalize_domain`.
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

fn user_key(user_id: &str) -> &str {
    if user_id.is_empty() {
        "_local"
    } else {
        user_id
    }
}

fn read_policy_from_doc(doc: &Value, user_id: &str) -> Value {
    let row = doc
        .as_object()
        .and_then(|o| o.get("users"))
        .and_then(Value::as_object)
        .and_then(|users| users.get(user_key(user_id)))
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

fn load_doc(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| json!({}))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if path == "/api/v4/browser/clients" {
        if !matches!(method, &Method::GET | &Method::HEAD) {
            return None;
        }
        if require_owner_id(principal).is_none() {
            return Some(v4_unauthorized(method, path, request_id));
        }
        if routes.has_recent_browser_poll() {
            return None;
        }
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({"clients": []}),
            request_id,
        ));
    }
    if path == "/api/v4/browser/credit-hub-quota" {
        if !matches!(method, &Method::GET | &Method::HEAD) {
            return None;
        }
        if require_owner_id(principal).is_none() {
            return Some(v4_unauthorized(method, path, request_id));
        }
        if routes.has_recent_browser_poll() {
            return None;
        }
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({"quota": Value::Null}),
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
        let user_id = owner_id.to_string();
        let file_path = store_path(routes);
        let policy = tokio::task::spawn_blocking(move || {
            let doc = load_doc(&file_path);
            read_policy_from_doc(&doc, &user_id)
        })
        .await
        .unwrap_or_else(|_| json!({"read_denied_domains": [], "write_grants": []}));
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
    let user_id = owner_id.to_string();

    let parsed = match parse_json_body(body, headers, false, false, Some(EXACT_FIELDS)) {
        Ok(map) => map,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };

    // If `grant` is an object, Python validates client_id against live connected browser clients.
    if parsed.get("grant").is_some_and(Value::is_object) {
        return None;
    }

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

    let revoke_obj = parsed.get("revoke").and_then(Value::as_object).cloned();

    let file_path = store_path(routes);

    // Pre-check whether `write_grants` introduces any grant identity not already present;
    // if so, fall through to Python so `get_connected_clients` can authorize it.
    if let Some(ref grants_list) = incoming_grants {
        let check_path = file_path.clone();
        let check_uid = user_id.clone();
        let current = tokio::task::spawn_blocking(move || {
            let doc = load_doc(&check_path);
            read_policy_from_doc(&doc, &check_uid)
        })
        .await
        .unwrap_or_else(|_| json!({"read_denied_domains": [], "write_grants": []}));

        let mut existing: HashSet<(String, String, String)> = HashSet::new();
        if let Some(arr) = current.get("write_grants").and_then(Value::as_array) {
            for row in arr {
                if let Some(obj) = row.as_object() {
                    let domain = normalize_domain(&value_to_string(obj.get("domain")));
                    let cid = value_to_string(obj.get("client_id").or_else(|| obj.get("clientId")));
                    let profile = value_to_string(obj.get("profile"));
                    existing.insert((domain, cid, profile));
                }
            }
        }
        for row in grants_list {
            let domain = normalize_domain(&value_to_string(row.get("domain")));
            let cid = value_to_string(row.get("client_id").or_else(|| row.get("clientId")));
            let profile = value_to_string(row.get("profile"));
            if !existing.contains(&(domain, cid, profile)) {
                return None;
            }
        }
    }

    let granted_by = principal
        .map(|ctx| {
            if let Some(oid) = ctx.owner_user_id {
                oid.to_string()
            } else {
                ctx.name.clone()
            }
        })
        .unwrap_or_else(|| user_id.clone());

    let result = tokio::task::spawn_blocking(move || {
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
                let users = users_val.as_object_mut().expect("users is object");
                let ukey = user_key(&user_id).to_owned();
                let row_val = users
                    .entry(ukey)
                    .or_insert_with(|| json!({"read_denied_domains": [], "write_grants": []}));
                if !row_val.is_object() {
                    *row_val = json!({"read_denied_domains": [], "write_grants": []});
                }
                let row = row_val.as_object_mut().expect("row is object");

                let mut mutated = false;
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
                    let cid =
                        value_to_string(revoke.get("client_id").or_else(|| revoke.get("clientId")));
                    let profile = value_to_string(revoke.get("profile"));
                    let grants_val = row
                        .entry("write_grants".to_owned())
                        .or_insert_with(|| Value::Array(Vec::new()));
                    if let Some(arr) = grants_val.as_array_mut() {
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
                    }
                    mutated = true;
                }

                let next_doc = Value::Object(root);
                let projected = read_policy_from_doc(&next_doc, &user_id);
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
