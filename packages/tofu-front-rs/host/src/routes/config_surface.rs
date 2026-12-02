//! Native Rust handlers for config-backed and control-surface API v4 routes:
//! - `GET` / `HEAD` `/api/v4/private-hosts` (`data/config/private_hosts.json`)
//! - `POST` `/api/v4/database/preferences` (`data/config/database_panel.json`, admin + personal)
//! - `GET` / `HEAD` `/api/v4/update/lifecycle-approvals` (`data/lifecycle_approvals.json`, admin)
//! - `GET` / `HEAD` `/api/v4/update/lifecycle-approvals/{approval_id}` (admin)
//! - `GET` / `HEAD` `/api/v4/audio/capabilities` (`model_routing.get` empty/no-offering fast-path;
//!   populated model-routing offerings fall through cleanly to Python's `RouteCandidateCompiler`)
//!
//! Intentionally kept proxied to Python:
//! - `POST`/`DELETE /api/v4/private-hosts*` (load-once Python `_cache` + `sync_search_config_if_loaded`)
//! - `PUT /api/v4/auth/mode` (Python `lib.auth_mode._cached` has no mtime invalidation)
//! - `POST /api/v4/update/lifecycle-approvals/{id}/decide` (human-UI cookie provenance + flock)

use crate::auth::AuthContext;
use crate::routes::{
    now_seconds, parse_json_body, percent_decode_segment, query_param, require_owner_id,
    tenant_id_str, update_json_file_atomic, v4_bad_request, v4_conditional_read_response,
    v4_conflict, v4_forbidden, v4_internal_error, v4_json_response, v4_not_found,
    v4_problem_with_code, v4_storage_problem, v4_unauthorized, JsonFileError, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::net::IpAddr;
use std::path::Path;

const DEFAULT_AUDIO_MAX_BYTES: i64 = 25 * 1024 * 1024;
const DEFAULT_AUDIO_MAX_DURATION_S: f64 = 600.0;

enum ConfigSurfaceRoute {
    PrivateHostsList,
    DatabasePreferencesPost,
    LifecycleApprovalsList,
    LifecycleApprovalGet(String),
    LifecycleApprovalDecide(String),
    AudioCapabilities,
}

fn match_route(method: &Method, path: &str) -> Option<ConfigSurfaceRoute> {
    match (method, path) {
        (&Method::GET | &Method::HEAD, "/api/v4/private-hosts") => {
            Some(ConfigSurfaceRoute::PrivateHostsList)
        }
        (&Method::POST, "/api/v4/database/preferences") => {
            Some(ConfigSurfaceRoute::DatabasePreferencesPost)
        }
        (&Method::GET | &Method::HEAD, "/api/v4/update/lifecycle-approvals") => {
            Some(ConfigSurfaceRoute::LifecycleApprovalsList)
        }
        (&Method::GET | &Method::HEAD, "/api/v4/audio/capabilities") => {
            Some(ConfigSurfaceRoute::AudioCapabilities)
        }
        _ => {
            if let Some(rest) = path.strip_prefix("/api/v4/update/lifecycle-approvals/") {
                if *method == Method::POST {
                    if let Some(raw_id) = rest.strip_suffix("/decide") {
                        if !raw_id.is_empty() && !raw_id.contains('/') {
                            let id = percent_decode_segment(raw_id)?;
                            return Some(ConfigSurfaceRoute::LifecycleApprovalDecide(id));
                        }
                    }
                } else if matches!(method, &Method::GET | &Method::HEAD)
                    && !rest.is_empty()
                    && !rest.contains('/')
                {
                    let id = percent_decode_segment(rest)?;
                    return Some(ConfigSurfaceRoute::LifecycleApprovalGet(id));
                }
            }
            None
        }
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST
        && (path == "/api/v4/database/preferences"
            || matches!(
                match_route(method, path),
                Some(ConfigSurfaceRoute::LifecycleApprovalDecide(_))
            ))
}

/// Mirror `lib/private_hosts.py:normalize_host` (returns `None` on unusable entry).
fn normalize_private_host(value: &str) -> Option<String> {
    let mut raw = value.trim().to_owned();
    if raw.is_empty() {
        return None;
    }
    if raw.contains("://") {
        let parsed = url::Url::parse(&raw).ok()?;
        let host = parsed.host_str()?;
        raw = if let Some(port) = parsed.port() {
            format!("{host}:{port}")
        } else {
            host.to_owned()
        };
    }
    raw = raw.split('/').next().unwrap_or("").to_owned();
    if let Some((_, after_at)) = raw.rsplit_once('@') {
        raw = after_at.to_owned();
    }
    raw = raw.trim().to_owned();
    if raw.starts_with('[') {
        raw = raw[1..].split(']').next().unwrap_or("").to_owned();
    } else {
        raw = raw.split(':').next().unwrap_or("").to_owned();
    }
    raw = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if raw.is_empty() {
        return None;
    }
    if raw.parse::<IpAddr>().is_ok() {
        return None;
    }
    if !raw.contains('.') && raw != "localhost" {
        return None;
    }
    Some(raw)
}

fn deployment_mode() -> String {
    std::env::var("TOFU_DEPLOYMENT_MODE")
        .unwrap_or_else(|_| "personal".to_owned())
        .trim()
        .to_ascii_lowercase()
}

fn expand_tilde_is_absolute(raw: &str) -> bool {
    if Path::new(raw).is_absolute() {
        return true;
    }
    if raw == "~" || raw.starts_with("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return Path::new(&home).is_absolute();
        }
    }
    false
}

fn merge_database_preferences(raw: &Value) -> Value {
    let mut enabled = false;
    let mut directory = String::new();
    let mut last_backup = Value::Null;
    if let Some(obj) = raw.as_object() {
        if let Some(backup) = obj.get("backup").and_then(Value::as_object) {
            if let Some(e) = backup.get("enabled") {
                enabled = match e {
                    Value::Bool(b) => *b,
                    Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0),
                    Value::String(s) => !s.is_empty(),
                    _ => false,
                };
            }
            if let Some(d) = backup.get("directory") {
                directory = match d {
                    Value::String(s) => s.clone(),
                    Value::Null => String::new(),
                    other => other.to_string(),
                };
            }
        }
        if let Some(lb) = obj.get("lastBackup") {
            last_backup = lb.clone();
        }
    }
    json!({
        "backup": {
            "enabled": enabled,
            "directory": directory,
        },
        "lastBackup": last_backup,
    })
}

fn restart_cooldown_sec() -> i64 {
    std::env::var("TOFU_LIFECYCLE_RESTART_COOLDOWN")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(0)
}

fn cooldown_remaining_for(last: Option<&Value>, now: f64, cooldown_sec: i64) -> i64 {
    if cooldown_sec <= 0 {
        return 0;
    }
    let Some(Value::Number(num)) = last else {
        return 0;
    };
    let Some(ts) = num.as_f64().filter(|v| v.is_finite()) else {
        return 0;
    };
    let rem = (cooldown_sec as f64 - (now - ts)) as i64;
    rem.max(0)
}

fn sweep_expired_records(records: &mut [Value], now: f64) -> bool {
    let mut changed = false;
    for rec in records.iter_mut() {
        let Some(obj) = rec.as_object_mut() else {
            continue;
        };
        let status = obj.get("status").and_then(Value::as_str);
        if matches!(status, Some("pending" | "approved")) {
            if let Some(exp) = obj.get("expires_at").and_then(Value::as_f64) {
                if now > exp {
                    obj.insert("status".to_owned(), Value::String("expired".to_owned()));
                    changed = true;
                }
            }
        }
    }
    changed
}

type SweptApprovals = (Vec<Value>, Option<Value>);

fn load_swept_approvals(approvals_path: &Path, now: f64) -> SweptApprovals {
    let outcome = update_json_file_atomic(
        approvals_path,
        json!({"records": []}),
        true,
        |current| -> Result<(Option<Value>, SweptApprovals), ()> {
            let mut doc = match current {
                Value::Null => {
                    let mut m = Map::new();
                    m.insert("records".to_owned(), Value::Array(Vec::new()));
                    m
                }
                Value::Object(m) => m,
                _ => return Err(()),
            };
            let Some(records_val) = doc.get_mut("records") else {
                return Err(());
            };
            let Some(records) = records_val.as_array_mut() else {
                return Err(());
            };
            if records.iter().any(|r| !r.is_object()) {
                return Err(());
            }
            let changed = sweep_expired_records(records, now);
            let out_records = records.clone();
            let last_restart = doc.get("last_restart_at").cloned();
            if changed {
                Ok((Some(Value::Object(doc)), (out_records, last_restart)))
            } else {
                Ok((None, (out_records, last_restart)))
            }
        },
    );
    outcome.unwrap_or_default()
}

fn audio_byte_cap() -> i64 {
    std::env::var("TOFU_AUDIO_MAX_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_AUDIO_MAX_BYTES)
}

fn max_audio_duration_s() -> f64 {
    std::env::var("TOFU_AUDIO_MAX_DURATION_S")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|&v| v.is_finite() && v > 0.0)
        .unwrap_or(DEFAULT_AUDIO_MAX_DURATION_S)
}

fn approved_ttl_sec() -> f64 {
    std::env::var("TOFU_LIFECYCLE_APPROVED_TTL")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(600) as f64
}

fn json_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_i64() != Some(0) && n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

pub(crate) fn is_human_ui_request(
    headers: &HeaderMap,
    query: Option<&str>,
    peer_ip: Option<IpAddr>,
    ctx: &AuthContext,
    owner_id: i64,
) -> bool {
    build_human_ui_provenance(headers, query, peer_ip, ctx, owner_id).is_ok()
}

fn build_human_ui_provenance(
    headers: &HeaderMap,
    query: Option<&str>,
    peer_ip: Option<IpAddr>,
    ctx: &AuthContext,
    owner_id: i64,
) -> Result<Value, &'static str> {
    let selected = crate::credential::select_credential(headers, query);
    let credential = if ctx.via_open_mode {
        "open-mode"
    } else if selected.source == crate::credential::Source::Cookie {
        "session"
    } else {
        ""
    };
    let site = headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let origin = headers
        .get("origin")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    let host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let browser = if !site.is_empty() {
        if site == "same-origin" {
            "fetch-metadata"
        } else {
            ""
        }
    } else if !origin.is_empty() {
        let origin_netloc = url::Url::parse(&origin)
            .ok()
            .and_then(|u| {
                u.host_str().map(|h| match u.port() {
                    Some(p) => format!("{h}:{p}").to_ascii_lowercase(),
                    None => h.to_ascii_lowercase(),
                })
            })
            .unwrap_or_default();
        if !origin_netloc.is_empty() && origin_netloc == host {
            "origin"
        } else {
            ""
        }
    } else {
        ""
    };
    if credential.is_empty() || browser.is_empty() {
        return Err(
            "human_approval_required: open the Tofu UI in your browser and decide there; API keys, scripts and agents cannot make this decision",
        );
    }
    let subject = if !ctx.key_id.is_empty() {
        ctx.key_id.clone()
    } else {
        format!("user:{owner_id}")
    };
    let ua: String = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .chars()
        .take(300)
        .collect();
    let remote_addr = peer_ip.map(|ip| ip.to_string()).unwrap_or_default();
    Ok(json!({
        "kind": "human-ui",
        "ownerUserId": owner_id,
        "subject": subject,
        "credential": credential,
        "browser": browser,
        "userAgent": ua,
        "remoteAddr": remote_addr,
    }))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    peer_ip: Option<IpAddr>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let route = match_route(method, path)?;
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

    match route {
        ConfigSurfaceRoute::PrivateHostsList => {
            let file_path = routes.config_dir().join("private_hosts.json");
            let hosts = tokio::task::spawn_blocking(move || {
                let text = match std::fs::read_to_string(&file_path) {
                    Ok(t) => t,
                    Err(_) => return Vec::new(),
                };
                let Ok(Value::Object(doc)) = serde_json::from_str::<Value>(&text) else {
                    return Vec::new();
                };
                let Some(Value::Array(raw_hosts)) = doc.get("hosts") else {
                    return Vec::new();
                };
                let mut rows: Vec<(bool, String, Value)> = Vec::new();
                for item in raw_hosts {
                    let Some(obj) = item.as_object() else {
                        continue;
                    };
                    let Some(raw_host) = obj.get("host").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some(host) = normalize_private_host(raw_host) else {
                        continue;
                    };
                    let label = match obj.get("label").and_then(Value::as_str) {
                        Some(s) if !s.is_empty() => s.chars().take(80).collect::<String>(),
                        _ => host.clone(),
                    };
                    let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                    let updated_at = obj.get("updated_at").and_then(Value::as_f64).unwrap_or(0.0);
                    let row = json!({
                        "host": host,
                        "label": label,
                        "enabled": enabled,
                        "updated_at": updated_at,
                    });
                    rows.push((!enabled, host, row));
                }
                rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                rows.into_iter().map(|(_, _, r)| r).collect()
            })
            .await
            .unwrap_or_default();

            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({"hosts": hosts}),
                request_id,
            ))
        }
        ConfigSurfaceRoute::DatabasePreferencesPost => {
            if principal.is_none_or(|ctx| !ctx.has_scope("admin")) {
                return Some(v4_forbidden(
                    method,
                    "Admin scope required",
                    path,
                    request_id,
                ));
            }
            if deployment_mode() != "personal" {
                return Some(v4_conflict(
                    method,
                    "database panel is available in personal deployments only",
                    path,
                    request_id,
                ));
            }
            let parsed = match parse_json_body(body, headers, false, false, Some(&["backup"])) {
                Ok(m) => m,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let backup = match parsed.get("backup") {
                None | Some(Value::Null) => Map::new(),
                Some(Value::Object(m)) => m.clone(),
                Some(_) => {
                    return Some(v4_bad_request(
                        method,
                        "backup must be an object",
                        path,
                        request_id,
                    ));
                }
            };
            let backup_enabled: Option<bool> = backup.get("enabled").map(|v| match v {
                Value::Bool(b) => *b,
                Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
                Value::String(s) => !s.is_empty(),
                Value::Null => false,
                _ => true,
            });
            let backup_directory: Option<String> = match backup.get("directory") {
                None | Some(Value::Null) => None,
                Some(val) => {
                    let dir = match val {
                        Value::String(s) => s.trim().to_owned(),
                        other => other.to_string().trim().to_owned(),
                    };
                    if !dir.is_empty() && !expand_tilde_is_absolute(&dir) {
                        return Some(v4_bad_request(
                            method,
                            "backup.directory must be absolute",
                            path,
                            request_id,
                        ));
                    }
                    Some(dir)
                }
            };
            let file_path = routes.config_dir().join("database_panel.json");
            let saved = tokio::task::spawn_blocking(move || {
                update_json_file_atomic(
                    &file_path,
                    json!({}),
                    false,
                    |current| -> Result<(Option<Value>, Value), ()> {
                        let mut cfg = match current {
                            Value::Object(m) => m,
                            _ => Map::new(),
                        };
                        let mut backup_obj = cfg
                            .get("backup")
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default();
                        if let Some(en) = backup_enabled {
                            backup_obj.insert("enabled".to_owned(), Value::Bool(en));
                        }
                        if let Some(dir) = backup_directory {
                            backup_obj.insert("directory".to_owned(), Value::String(dir));
                        }
                        cfg.insert("backup".to_owned(), Value::Object(backup_obj));
                        let next = Value::Object(cfg);
                        let merged = merge_database_preferences(&next);
                        Ok((Some(next), merged))
                    },
                )
            })
            .await;

            match saved {
                Ok(Ok(prefs)) => Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"preferences": prefs}),
                    request_id,
                )),
                Ok(Err(JsonFileError::Io(msg) | JsonFileError::Corrupt(msg))) => {
                    Some(v4_internal_error(method, &msg, path, request_id))
                }
                Ok(Err(JsonFileError::Mutator(()))) | Err(_) => Some(v4_internal_error(
                    method,
                    "Failed to save database preferences",
                    path,
                    request_id,
                )),
            }
        }
        ConfigSurfaceRoute::LifecycleApprovalsList => {
            if principal.is_none_or(|ctx| !ctx.has_scope("admin")) {
                return Some(v4_forbidden(
                    method,
                    "Admin scope required",
                    path,
                    request_id,
                ));
            }
            let status_filter = query_param(query, "status")
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let action_filter = query_param(query, "action")
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let approvals_path = routes.data_dir().join("lifecycle_approvals.json");
            let state_path = routes.data_dir().join("lifecycle_state.json");
            let cooldown_sec = restart_cooldown_sec();
            let now = now_seconds();

            let (records, cooldown_remaining) = tokio::task::spawn_blocking(move || {
                let (all_records, approval_last) = load_swept_approvals(&approvals_path, now);
                let mut filtered: Vec<Value> = all_records
                    .into_iter()
                    .filter(|r| {
                        let ok_status = status_filter
                            .as_deref()
                            .is_none_or(|s| r.get("status").and_then(Value::as_str) == Some(s));
                        let ok_action = action_filter
                            .as_deref()
                            .is_none_or(|a| r.get("action").and_then(Value::as_str) == Some(a));
                        ok_status && ok_action
                    })
                    .collect();
                filtered.sort_by(|a, b| {
                    let ta = a.get("requested_at").and_then(Value::as_f64).unwrap_or(0.0);
                    let tb = b.get("requested_at").and_then(Value::as_f64).unwrap_or(0.0);
                    tb.total_cmp(&ta)
                });
                filtered.truncate(50);

                let legacy_last = std::fs::read_to_string(&state_path)
                    .ok()
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                    .and_then(|v| v.get("last_restart_at").cloned());
                let rem = cooldown_remaining_for(approval_last.as_ref(), now, cooldown_sec).max(
                    cooldown_remaining_for(legacy_last.as_ref(), now, cooldown_sec),
                );
                (filtered, rem)
            })
            .await
            .unwrap_or_else(|_| (Vec::new(), 0));

            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "records": records,
                    "cooldownRemainingSec": cooldown_remaining,
                }),
                request_id,
            ))
        }
        ConfigSurfaceRoute::LifecycleApprovalGet(approval_id) => {
            if principal.is_none_or(|ctx| !ctx.has_scope("admin")) {
                return Some(v4_forbidden(
                    method,
                    "Admin scope required",
                    path,
                    request_id,
                ));
            }
            let approvals_path = routes.data_dir().join("lifecycle_approvals.json");
            let now = now_seconds();
            let found = tokio::task::spawn_blocking(move || {
                let (records, _) = load_swept_approvals(&approvals_path, now);
                records
                    .into_iter()
                    .find(|r| r.get("id").and_then(Value::as_str) == Some(approval_id.as_str()))
            })
            .await
            .ok()
            .flatten();

            match found {
                Some(rec) => Some(v4_conditional_read_response(
                    method,
                    headers,
                    &json!({"record": rec}),
                    request_id,
                )),
                None => Some(v4_not_found(
                    method,
                    "Unknown approval id",
                    path,
                    request_id,
                )),
            }
        }
        ConfigSurfaceRoute::LifecycleApprovalDecide(approval_id) => {
            let Some(ctx) = principal else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            if !ctx.has_scope("admin") {
                return Some(v4_forbidden(
                    method,
                    "Admin scope required",
                    path,
                    request_id,
                ));
            }
            let parsed = match parse_json_body(body, headers, false, false, Some(&["approved"])) {
                Ok(m) => m,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let approved = json_truthy(parsed.get("approved"));
            let provenance = match build_human_ui_provenance(headers, query, peer_ip, ctx, owner_id)
            {
                Ok(p) => p,
                Err(detail) => {
                    return Some(v4_problem_with_code(
                        method,
                        StatusCode::FORBIDDEN,
                        "permission",
                        detail,
                        path,
                        request_id,
                    ));
                }
            };
            let decide_ua = provenance
                .get("userAgent")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let assurance =
                if provenance.get("credential").and_then(Value::as_str) == Some("session") {
                    "authenticated"
                } else {
                    "advisory"
                };
            let approvals_path = routes.data_dir().join("lifecycle_approvals.json");
            let now = now_seconds();
            let ttl = approved_ttl_sec();
            let result = tokio::task::spawn_blocking(move || {
                update_json_file_atomic(
                    &approvals_path,
                    json!({"records": []}),
                    true,
                    move |current| -> Result<(Option<Value>, Option<Value>), String> {
                        let mut doc = match current {
                            Value::Null => {
                                let mut m = Map::new();
                                m.insert("records".to_owned(), Value::Array(Vec::new()));
                                m
                            }
                            Value::Object(m) => m,
                            _ => {
                                return Err("lifecycle approval store has invalid shape".to_owned())
                            }
                        };
                        let Some(records) = doc.get_mut("records").and_then(Value::as_array_mut)
                        else {
                            return Err("lifecycle approval store has invalid shape".to_owned());
                        };
                        if records.iter().any(|r| !r.is_object()) {
                            return Err(
                                "lifecycle approval store contains an invalid record".to_owned()
                            );
                        }
                        sweep_expired_records(records, now);
                        let mut updated_rec: Option<Value> = None;
                        for rec in records.iter_mut() {
                            let Some(obj) = rec.as_object_mut() else {
                                continue;
                            };
                            if obj.get("id").and_then(Value::as_str) != Some(approval_id.as_str()) {
                                continue;
                            }
                            let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
                            let revoking = !approved && status == "approved";
                            if status != "pending" && !revoking {
                                break;
                            }
                            if revoking {
                                obj.insert("revoked_at".to_owned(), Value::from(now));
                                obj.remove("expires_at");
                            }
                            obj.insert(
                                "status".to_owned(),
                                Value::String(
                                    if approved { "approved" } else { "denied" }.to_owned(),
                                ),
                            );
                            obj.insert("decided_at".to_owned(), Value::from(now));
                            obj.insert("decided_by".to_owned(), Value::String("ui".to_owned()));
                            obj.insert("decide_ua".to_owned(), Value::String(decide_ua.clone()));
                            obj.insert("decided_via".to_owned(), provenance.clone());
                            obj.insert(
                                "decided_assurance".to_owned(),
                                Value::String(assurance.to_owned()),
                            );
                            if approved {
                                obj.insert("expires_at".to_owned(), Value::from(now + ttl));
                            }
                            updated_rec = Some(Value::Object(obj.clone()));
                            break;
                        }
                        Ok((Some(Value::Object(doc)), updated_rec))
                    },
                )
            })
            .await;

            match result {
                Ok(Ok(Some(rec))) => Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"record": rec}),
                    request_id,
                )),
                Ok(Ok(None)) => Some(v4_not_found(
                    method,
                    "Unknown, expired or already-decided approval id",
                    path,
                    request_id,
                )),
                Ok(Err(JsonFileError::Mutator(msg))) => {
                    Some(v4_internal_error(method, &msg, path, request_id))
                }
                Ok(Err(err)) => Some(v4_internal_error(
                    method,
                    &format!("{err:?}"),
                    path,
                    request_id,
                )),
                Err(err) => Some(v4_internal_error(
                    method,
                    &err.to_string(),
                    path,
                    request_id,
                )),
            }
        }
        ConfigSurfaceRoute::AudioCapabilities => {
            let mut payload = Map::new();
            payload.insert("owner_user_id".to_owned(), Value::from(owner_id));
            payload.insert(
                "tenant_id".to_owned(),
                Value::String(tenant_id_str(principal)),
            );
            let raw = match routes.query("model_routing.get", payload).await {
                Ok(v) => v,
                Err(err) => {
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
            };
            // Check whether any offerings exist in the stored model-routing document.
            let has_offerings = raw
                .get("document")
                .and_then(|d| d.get("offerings"))
                .and_then(Value::as_array)
                .is_some_and(|arr| !arr.is_empty());
            if has_offerings {
                // Populated offerings fall through cleanly to Python's `RouteCandidateCompiler`.
                return None;
            }
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "available": false,
                    "models": [],
                    "maxBytes": audio_byte_cap(),
                    "maxDurationS": max_audio_duration_s(),
                }),
                request_id,
            ))
        }
    }
}
