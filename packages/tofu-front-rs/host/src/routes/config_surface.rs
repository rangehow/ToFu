//! Native Rust handlers for config-backed and control-surface API v4 routes:
//! - `GET` / `HEAD` `/api/v4/private-hosts` (`data/config/private_hosts.json`)
//! - `POST` `/api/v4/private-hosts` (upsert)
//! - `POST` `/api/v4/private-hosts/{host}/toggle` (enable/disable)
//! - `DELETE` `/api/v4/private-hosts/{host}` (remove)
//! - `GET` / `HEAD` `/api/v4/features` (`data/config/features.json` + env defaults)
//! - `POST` `/api/v4/features` (admin: merge into `features.json`)
//! - `POST` `/api/v4/database/preferences` (`data/config/database_panel.json`, admin + personal)
//! - `GET` / `HEAD` `/api/v4/database/migration` (personal + admin; disk checkpoint or idle `null`)
//! - `POST` `/api/v4/database/migration/cancel` (personal + admin; idle `409 no_migration`, live/checkpoint falls through)
//! - `GET` / `HEAD` `/api/v4/feishu/status` (unconfigured fast-path; configured bot falls through)
//! - `GET` / `HEAD` `/api/v4/update/lifecycle-approvals` (`data/lifecycle_approvals.json`, admin)
//! - `GET` / `HEAD` `/api/v4/update/lifecycle-approvals/{approval_id}` (admin)
//! - `POST` `/api/v4/update/lifecycle-approvals/{approval_id}/decide` (admin + human-UI provenance)
//! - `GET` / `HEAD` `/api/v4/audio/capabilities` (resolves the owner's
//!   transcription-capable provider target, mirroring the transcribe POST)

use crate::auth::AuthContext;
use crate::routes::capabilities::read_features_flags_async;
use crate::routes::database_panel::read_regular_nofollow_to_string_bounded;
use crate::routes::{
    now_seconds, parse_json_body, percent_decode_segment, query_param, require_owner_id,
    tenant_id_str, update_json_file_atomic, v4_bad_request, v4_conditional_read_response,
    v4_conflict, v4_forbidden, v4_internal_error, v4_json_response, v4_not_found,
    v4_problem_with_code, v4_unauthorized, JsonFileError, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::net::IpAddr;
use std::path::Path;

const DEFAULT_AUDIO_MAX_BYTES: i64 = 25 * 1024 * 1024;
const DEFAULT_AUDIO_MAX_DURATION_S: f64 = 600.0;
const MIGRATION_CHECKPOINT_NAME: &str = "tofudb-import-checkpoint.json";
const MIGRATION_PROGRESS_NAME: &str = "tofudb-import-progress.json";
const MIGRATION_SOURCE_COPY_DIR: &str = "migration";
const MIGRATION_SOURCE_COPY_NAME: &str = "tofudb-migration-source.sqlite3";

enum ConfigSurfaceRoute {
    PrivateHostsList,
    PrivateHostsUpsert,
    PrivateHostToggle(String),
    PrivateHostDelete(String),
    FeaturesGet,
    FeaturesPost,
    DatabasePreferencesPost,
    DatabaseMigrationGet,
    DatabaseMigrationCancelPost,
    FeishuStatus,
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
        (&Method::POST, "/api/v4/private-hosts") => Some(ConfigSurfaceRoute::PrivateHostsUpsert),
        (&Method::GET | &Method::HEAD, "/api/v4/features") => Some(ConfigSurfaceRoute::FeaturesGet),
        (&Method::POST, "/api/v4/features") => Some(ConfigSurfaceRoute::FeaturesPost),
        (&Method::POST, "/api/v4/database/preferences") => {
            Some(ConfigSurfaceRoute::DatabasePreferencesPost)
        }
        (&Method::GET | &Method::HEAD, "/api/v4/database/migration") => {
            Some(ConfigSurfaceRoute::DatabaseMigrationGet)
        }
        (&Method::POST, "/api/v4/database/migration/cancel") => {
            Some(ConfigSurfaceRoute::DatabaseMigrationCancelPost)
        }
        (&Method::GET | &Method::HEAD, "/api/v4/feishu/status") => {
            Some(ConfigSurfaceRoute::FeishuStatus)
        }
        (&Method::GET | &Method::HEAD, "/api/v4/update/lifecycle-approvals") => {
            Some(ConfigSurfaceRoute::LifecycleApprovalsList)
        }
        (&Method::GET | &Method::HEAD, "/api/v4/audio/capabilities") => {
            Some(ConfigSurfaceRoute::AudioCapabilities)
        }
        _ => {
            if let Some(rest) = path.strip_prefix("/api/v4/private-hosts/") {
                if *method == Method::POST {
                    if let Some(raw_host) = rest.strip_suffix("/toggle") {
                        if !raw_host.is_empty() && !raw_host.contains('/') {
                            let host = percent_decode_segment(raw_host)?;
                            return Some(ConfigSurfaceRoute::PrivateHostToggle(host));
                        }
                    }
                } else if *method == Method::DELETE && !rest.is_empty() && !rest.contains('/') {
                    let host = percent_decode_segment(rest)?;
                    return Some(ConfigSurfaceRoute::PrivateHostDelete(host));
                }
            }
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
    matches!(
        match_route(method, path),
        Some(
            ConfigSurfaceRoute::PrivateHostsUpsert
                | ConfigSurfaceRoute::PrivateHostToggle(_)
                | ConfigSurfaceRoute::PrivateHostDelete(_)
                | ConfigSurfaceRoute::FeaturesPost
                | ConfigSurfaceRoute::DatabasePreferencesPost
                | ConfigSurfaceRoute::DatabaseMigrationCancelPost
                | ConfigSurfaceRoute::LifecycleApprovalDecide(_)
        )
    )
}

/// Mirror `packages/tofu-core-utils/src/network_auth` with exact error strings.
fn normalize_private_host_checked(value: &str) -> Result<String, String> {
    let mut raw = value.trim().to_owned();
    if raw.is_empty() {
        return Err("host is required".to_owned());
    }
    if raw.contains("://") {
        let parsed = url::Url::parse(&raw).ok();
        raw = parsed
            .and_then(|u| {
                u.host_str().map(|host| match u.port() {
                    Some(port) => format!("{host}:{port}"),
                    None => host.to_owned(),
                })
            })
            .unwrap_or_default();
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
        return Err("host is required".to_owned());
    }
    if raw.parse::<IpAddr>().is_ok() {
        return Err(
            "bare IP addresses are not accepted — allowlist the HOSTNAME instead. Internal load balancers rotate their address between lookups, so an IP entry silently stops matching."
                .to_owned(),
        );
    }
    if !raw.contains('.') && raw != "localhost" {
        return Err(format!(
            "'{raw}' is not a qualified hostname (expected e.g. host.example.com)"
        ));
    }
    Ok(raw)
}

/// Mirror `packages/tofu-core-utils/src/network_auth` (returns `None` on unusable entry).
fn normalize_private_host(value: &str) -> Option<String> {
    normalize_private_host_checked(value).ok()
}

fn load_normalized_private_host_rows(doc: &Value) -> Vec<Value> {
    let Some(Value::Array(raw_hosts)) = doc.as_object().and_then(|m| m.get("hosts")) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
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
        rows.push(json!({
            "host": host,
            "label": label,
            "enabled": enabled,
            "updated_at": updated_at,
        }));
    }
    rows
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

pub(in crate::routes) fn list_pending_lifecycle_approvals(data_dir: &Path, now: f64) -> Vec<Value> {
    let approvals_path = data_dir.join("lifecycle_approvals.json");
    let (records, _) = load_swept_approvals(&approvals_path, now);
    records
        .into_iter()
        .filter(|r| r.get("status").and_then(Value::as_str) == Some("pending"))
        .collect()
}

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

fn read_resumable_migration_job(data_dir: &Path) -> Option<Value> {
    let checkpoint = data_dir.join(MIGRATION_CHECKPOINT_NAME);
    let source_copy = data_dir
        .join(MIGRATION_SOURCE_COPY_DIR)
        .join(MIGRATION_SOURCE_COPY_NAME);
    let authority = data_dir.join("tofudb-authority");
    if !(checkpoint.is_file() && source_copy.is_file() && authority.is_dir()) {
        return None;
    }
    let mut progress = json!({
        "phase": "import",
        "percent": 15,
        "message": "Resume the interrupted migration",
        "domain": "",
        "rows": 0,
        "total": 0,
    });
    let progress_path = data_dir.join(MIGRATION_PROGRESS_NAME);
    if let Ok(text) =
        read_regular_nofollow_to_string_bounded(&progress_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
    {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) {
            let index = map.get("index").and_then(Value::as_i64).unwrap_or(0).max(0);
            let domains = map
                .get("domains")
                .and_then(Value::as_i64)
                .unwrap_or(1)
                .max(1);
            let rows = map.get("rows").and_then(Value::as_i64).unwrap_or(0).max(0);
            let total = map.get("total").and_then(Value::as_i64).unwrap_or(0).max(0);
            let mut fraction = if total > 0 {
                (rows as f64 / total as f64).min(1.0)
            } else {
                0.0
            };
            if json_truthy(map.get("complete")) {
                fraction = 1.0;
            }
            let percent =
                (15.0 + 75.0 * ((index as f64 + fraction) / domains as f64)).clamp(0.0, 100.0);
            let domain = map
                .get("domain")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let message = if total > 0 {
                format!("Importing {domain} ({rows}/{total} rows)")
            } else if rows > 0 {
                format!("Importing {domain} ({rows} rows)")
            } else {
                format!("Importing {domain}")
            };
            progress = json!({
                "phase": "import",
                "percent": percent,
                "message": message,
                "domain": domain,
                "rows": rows,
                "total": total,
                "updatedAt": now_seconds(),
            });
        }
    }
    Some(json!({
        "id": "resumable",
        "state": "resumable",
        "phase": "import",
        "startedAt": 0.0,
        "finishedAt": 0.0,
        "error": "",
        "resumeSupported": true,
        "cancelRequested": false,
        "writesPaused": false,
        "restartRequired": false,
        "progress": progress,
    }))
}

fn read_feishu_idle_state(config_dir: &Path) -> Option<Value> {
    let mut app_id = std::env::var("FEISHU_APP_ID").unwrap_or_default();
    let mut app_secret = std::env::var("FEISHU_APP_SECRET").unwrap_or_default();
    let mut allowed: BTreeSet<String> = std::env::var("FEISHU_ALLOWED_USERS")
        .unwrap_or_default()
        .split(',')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();

    // Check server_config.json for GUI-applied Feishu configuration.
    let sc_path = config_dir.join("server_config.json");
    if let Ok(text) =
        read_regular_nofollow_to_string_bounded(&sc_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
    {
        if let Ok(Value::Object(doc)) = serde_json::from_str::<Value>(&text) {
            if let Some(feishu) = doc.get("feishu").and_then(Value::as_object) {
                if let Some(v) = feishu.get("app_id") {
                    app_id = v.as_str().unwrap_or("").to_owned();
                }
                if let Some(v) = feishu.get("app_secret") {
                    app_secret = v.as_str().unwrap_or("").to_owned();
                }
                if let Some(arr) = feishu.get("allowed_users").and_then(Value::as_array) {
                    allowed.clear();
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            allowed.insert(s.to_owned());
                        }
                    }
                }
            }
        }
    }

    let configured = !app_id.is_empty() && !app_secret.is_empty();
    let app_id_masked = if app_id.chars().count() > 4 {
        let tail: String = app_id
            .chars()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("***{tail}")
    } else {
        String::new()
    };

    Some(json!({
        "enabled": configured,
        "connected": false,
        "status": if configured {
            json!({
                "state": "runtime_unavailable",
                "detail": "Feishu native bot runtime is not enabled on this server",
            })
        } else {
            json!({"state": "disabled", "detail": ""})
        },
        "app_id_masked": app_id_masked,
        "has_secret": !app_secret.is_empty(),
        "active_users": 0,
        "allowed_users": allowed.into_iter().collect::<Vec<_>>(),
    }))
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

pub(crate) fn build_human_ui_provenance(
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

/// Mirror `packages/tofu-front-rs/host/src/routes` (`_ui_provenance`).
pub(crate) fn build_request_provenance(
    headers: &HeaderMap,
    query: Option<&str>,
    peer_ip: Option<IpAddr>,
    ctx: &AuthContext,
    owner_id: i64,
) -> Value {
    if let Ok(human) = build_human_ui_provenance(headers, query, peer_ip, ctx, owner_id) {
        return human;
    }
    let selected = crate::credential::select_credential(headers, query);
    let source = selected.source.as_str();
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
    json!({
        "kind": "authenticated-request",
        "ownerUserId": owner_id,
        "subject": subject,
        "credential": source,
        "browser": browser,
        "userAgent": ua,
        "remoteAddr": remote_addr,
    })
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    peer_ip: Option<IpAddr>,
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, body, peer_ip, principal, request_id,
    ))
}

async fn handle_inner(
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
            let hosts = crate::spawn_blocking(move || {
                let text = match read_regular_nofollow_to_string_bounded(
                    &file_path,
                    crate::MAX_NATIVE_JSON_BODY_BYTES,
                ) {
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
        ConfigSurfaceRoute::PrivateHostsUpsert => {
            let parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&["enabled", "host", "label"]),
            ) {
                Ok(m) => m,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let raw_host = match parsed.get("host") {
                Some(Value::String(s)) => s.trim().to_owned(),
                Some(Value::Null) | None => String::new(),
                Some(other) => other.to_string().trim().to_owned(),
            };
            if raw_host.is_empty() {
                return Some(v4_bad_request(method, "host is required", path, request_id));
            }
            let normalized = match normalize_private_host_checked(&raw_host) {
                Ok(h) => h,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let label_opt: Option<String> = match parsed.get("label") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.trim().chars().take(80).collect()),
                Some(other) => Some(other.to_string().trim().chars().take(80).collect()),
            };
            let enabled_opt: Option<bool> = match parsed.get("enabled") {
                None | Some(Value::Null) => None,
                Some(v) => Some(json_truthy(Some(v))),
            };
            let file_path = routes.config_dir().join("private_hosts.json");
            let now = now_seconds();
            let saved = crate::spawn_blocking(move || {
                update_json_file_atomic(
                    &file_path,
                    json!({"version": 1, "hosts": []}),
                    false,
                    move |current| -> Result<(Option<Value>, Value), ()> {
                        let mut rows = load_normalized_private_host_rows(&current);
                        let pos = rows.iter().position(|r| {
                            r.get("host").and_then(Value::as_str) == Some(normalized.as_str())
                        });
                        let mut row = match pos {
                            Some(idx) => rows[idx].as_object().cloned().unwrap_or_default(),
                            None => {
                                let mut m = Map::new();
                                m.insert("host".to_owned(), Value::String(normalized.clone()));
                                m.insert("label".to_owned(), Value::String(normalized.clone()));
                                m.insert("enabled".to_owned(), Value::Bool(true));
                                m.insert("updated_at".to_owned(), Value::from(0.0));
                                m
                            }
                        };
                        if let Some(ref lbl) = label_opt {
                            let final_lbl = if lbl.is_empty() {
                                normalized.clone()
                            } else {
                                lbl.clone()
                            };
                            row.insert("label".to_owned(), Value::String(final_lbl));
                        }
                        if let Some(en) = enabled_opt {
                            row.insert("enabled".to_owned(), Value::Bool(en));
                        }
                        row.insert("updated_at".to_owned(), Value::from(now));
                        let row_val = Value::Object(row);
                        if let Some(idx) = pos {
                            rows[idx] = row_val.clone();
                        } else {
                            rows.push(row_val.clone());
                        }
                        let next = json!({"version": 1, "hosts": rows});
                        Ok((Some(next), row_val))
                    },
                )
            })
            .await;
            match saved {
                Ok(Ok(row)) => Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"host": row}),
                    request_id,
                )),
                Ok(Err(JsonFileError::Io(msg) | JsonFileError::Corrupt(msg))) => {
                    Some(v4_internal_error(method, &msg, path, request_id))
                }
                Ok(Err(JsonFileError::Mutator(()))) | Err(_) => Some(v4_internal_error(
                    method,
                    "Failed to save private host",
                    path,
                    request_id,
                )),
            }
        }
        ConfigSurfaceRoute::PrivateHostToggle(raw_host) => {
            let parsed = match parse_json_body(body, headers, false, false, Some(&["enabled"])) {
                Ok(m) => m,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let enabled = match parsed.get("enabled") {
                None => true,
                Some(v) => json_truthy(Some(v)),
            };
            let Some(normalized) = normalize_private_host(&raw_host) else {
                return Some(v4_not_found(
                    method,
                    &format!("Unknown host: {raw_host}"),
                    path,
                    request_id,
                ));
            };
            let file_path = routes.config_dir().join("private_hosts.json");
            let now = now_seconds();
            let toggled = crate::spawn_blocking(move || {
                update_json_file_atomic(
                    &file_path,
                    json!({"version": 1, "hosts": []}),
                    false,
                    move |current| -> Result<(Option<Value>, bool), ()> {
                        let mut rows = load_normalized_private_host_rows(&current);
                        let mut found = false;
                        for item in &mut rows {
                            if let Some(obj) = item.as_object_mut() {
                                if obj.get("host").and_then(Value::as_str)
                                    == Some(normalized.as_str())
                                {
                                    obj.insert("enabled".to_owned(), Value::Bool(enabled));
                                    obj.insert("updated_at".to_owned(), Value::from(now));
                                    found = true;
                                    break;
                                }
                            }
                        }
                        if found {
                            Ok((Some(json!({"version": 1, "hosts": rows})), true))
                        } else {
                            Ok((None, false))
                        }
                    },
                )
            })
            .await;
            match toggled {
                Ok(Ok(true)) => Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"host": raw_host, "enabled": enabled}),
                    request_id,
                )),
                Ok(Ok(false)) => Some(v4_not_found(
                    method,
                    &format!("Unknown host: {raw_host}"),
                    path,
                    request_id,
                )),
                Ok(Err(JsonFileError::Io(msg) | JsonFileError::Corrupt(msg))) => {
                    Some(v4_internal_error(method, &msg, path, request_id))
                }
                Ok(Err(JsonFileError::Mutator(()))) | Err(_) => Some(v4_internal_error(
                    method,
                    "Failed to update private host",
                    path,
                    request_id,
                )),
            }
        }
        ConfigSurfaceRoute::PrivateHostDelete(raw_host) => {
            let Some(normalized) = normalize_private_host(&raw_host) else {
                return Some(v4_not_found(
                    method,
                    &format!("Unknown host: {raw_host}"),
                    path,
                    request_id,
                ));
            };
            let file_path = routes.config_dir().join("private_hosts.json");
            let deleted = crate::spawn_blocking(move || {
                update_json_file_atomic(
                    &file_path,
                    json!({"version": 1, "hosts": []}),
                    false,
                    move |current| -> Result<(Option<Value>, bool), ()> {
                        let mut rows = load_normalized_private_host_rows(&current);
                        let before = rows.len();
                        rows.retain(|item| {
                            item.get("host").and_then(Value::as_str) != Some(normalized.as_str())
                        });
                        if rows.len() < before {
                            Ok((Some(json!({"version": 1, "hosts": rows})), true))
                        } else {
                            Ok((None, false))
                        }
                    },
                )
            })
            .await;
            match deleted {
                Ok(Ok(true)) => Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"host": raw_host}),
                    request_id,
                )),
                Ok(Ok(false)) => Some(v4_not_found(
                    method,
                    &format!("Unknown host: {raw_host}"),
                    path,
                    request_id,
                )),
                Ok(Err(JsonFileError::Io(msg) | JsonFileError::Corrupt(msg))) => {
                    Some(v4_internal_error(method, &msg, path, request_id))
                }
                Ok(Err(JsonFileError::Mutator(()))) | Err(_) => Some(v4_internal_error(
                    method,
                    "Failed to delete private host",
                    path,
                    request_id,
                )),
            }
        }
        ConfigSurfaceRoute::FeaturesGet => {
            let flags = read_features_flags_async(&routes.config_dir()).await;
            Some(v4_conditional_read_response(
                method,
                headers,
                &Value::Object(flags),
                request_id,
            ))
        }
        ConfigSurfaceRoute::FeaturesPost => {
            if principal.is_none_or(|ctx| !ctx.has_scope("admin")) {
                return Some(v4_forbidden(
                    method,
                    "Admin scope required",
                    path,
                    request_id,
                ));
            }
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            const MANAGED_KEYS: [&str; 3] =
                ["pptx_translate_enabled", "cache_extended_ttl", "debug_mode"];
            let updates: Vec<(&'static str, bool)> = MANAGED_KEYS
                .iter()
                .filter_map(|&k| parsed.get(k).map(|v| (k, json_truthy(Some(v)))))
                .collect();
            let file_path = routes.config_dir().join("features.json");
            let saved = crate::spawn_blocking(move || {
                type FeatureUpdate = (Option<Value>, (Map<String, Value>, Vec<String>));
                update_json_file_atomic(
                    &file_path,
                    json!({}),
                    true,
                    move |current| -> Result<FeatureUpdate, ()> {
                        let mut doc = match current {
                            Value::Null => Map::new(),
                            Value::Object(m) => m,
                            _ => return Err(()),
                        };
                        let mut changed = Vec::new();
                        for (k, new_val) in &updates {
                            let old_val = doc.get(*k).cloned();
                            let new_v = Value::Bool(*new_val);
                            doc.insert((*k).to_owned(), new_v.clone());
                            if old_val.as_ref() != Some(&new_v) {
                                changed.push((*k).to_owned());
                            }
                        }
                        let out_doc = doc.clone();
                        let write_doc = if changed.is_empty() {
                            None
                        } else {
                            Some(Value::Object(doc))
                        };
                        Ok((write_doc, (out_doc, changed)))
                    },
                )
            })
            .await;

            match saved {
                Ok(Ok((saved_doc, changed))) => Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "saved": Value::Object(saved_doc),
                        "needs_restart": false,
                        "changed": changed,
                    }),
                    request_id,
                )),
                _ => Some(v4_internal_error(
                    method,
                    "internal_error",
                    path,
                    request_id,
                )),
            }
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
            let saved = crate::spawn_blocking(move || {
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

            let (records, cooldown_remaining) = crate::spawn_blocking(move || {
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

                let legacy_last = read_regular_nofollow_to_string_bounded(
                    &state_path,
                    crate::MAX_NATIVE_JSON_BODY_BYTES,
                )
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
            let found = crate::spawn_blocking(move || {
                let (records, _) = load_swept_approvals(&approvals_path, now);
                records
                    .into_iter()
                    .find(|r| r.get("id").and_then(Value::as_str) == Some(approval_id.as_str()))
            })
            .await
            .ok()
            .flatten();

            match found {
                Some(mut rec) => {
                    super::lifecycle_restart::project_outcome(routes, &mut rec).await;
                    Some(v4_conditional_read_response(
                        method,
                        headers,
                        &json!({"record": rec}),
                        request_id,
                    ))
                }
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
            let approval_id_for_task = approval_id.clone();
            let result = crate::spawn_blocking(move || {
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
                            if obj.get("id").and_then(Value::as_str)
                                != Some(approval_id_for_task.as_str())
                            {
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
                Ok(Ok(Some(rec))) => {
                    routes.notify_attention_changed(owner_id, "lifecycle_approval");
                    Some(v4_json_response(
                        method,
                        StatusCode::OK,
                        &json!({"record": rec}),
                        request_id,
                    ))
                }
                Ok(Ok(None)) => Some(v4_not_found(
                    method,
                    "Unknown, expired or already-decided approval id",
                    path,
                    request_id,
                )),
                Ok(Err(JsonFileError::Mutator(msg))) => {
                    Some(v4_internal_error(method, &msg, path, request_id))
                }
                Ok(Err(err)) => {
                    eprintln!(
                        "[config_surface] lifecycle_approval_decide persist failed owner_id={owner_id} approval_id={approval_id} request_id={request_id} detail={err:?}"
                    );
                    Some(v4_internal_error(
                        method,
                        "Failed to persist lifecycle approval decision",
                        path,
                        request_id,
                    ))
                }
                Err(err) => Some(v4_internal_error(
                    method,
                    &err.to_string(),
                    path,
                    request_id,
                )),
            }
        }
        ConfigSurfaceRoute::DatabaseMigrationGet => {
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
            let data_dir = routes.data_dir();
            let job = crate::spawn_blocking(move || read_resumable_migration_job(&data_dir))
                .await
                .unwrap_or(None);
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({"job": job}),
                request_id,
            ))
        }
        ConfigSurfaceRoute::DatabaseMigrationCancelPost => {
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
            let checkpoint = routes.data_dir().join(MIGRATION_CHECKPOINT_NAME);
            if tokio::fs::metadata(&checkpoint)
                .await
                .is_ok_and(|m| m.is_file())
            {
                match tokio::fs::remove_file(&checkpoint).await {
                    Ok(()) => {
                        return Some(v4_json_response(
                            method,
                            StatusCode::OK,
                            &json!({"cancelled": true}),
                            request_id,
                        ))
                    }
                    Err(error) => {
                        return Some(v4_internal_error(
                            method,
                            &format!("failed to clear migration checkpoint: {error}"),
                            path,
                            request_id,
                        ))
                    }
                }
            }
            Some(v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "no_migration",
                "no database migration is available",
                path,
                request_id,
            ))
        }
        ConfigSurfaceRoute::FeishuStatus => {
            let config_dir = routes.config_dir();
            let Some(state) = crate::spawn_blocking(move || read_feishu_idle_state(&config_dir))
                .await
                .ok()
                .flatten()
            else {
                return Some(v4_internal_error(
                    method,
                    "Failed to read Feishu status",
                    path,
                    request_id,
                ));
            };
            Some(v4_conditional_read_response(
                method, headers, &state, request_id,
            ))
        }
        ConfigSurfaceRoute::AudioCapabilities => {
            // Mirror the transcribe POST's own resolution: voice input is
            // available exactly when the owner's routing document offers a
            // transcription-capable target. The old hard-coded "no endpoint"
            // stub left the composer voice button permanently hidden even
            // with a transcription offering configured.
            let (available, models) = match require_owner_id(principal) {
                Some(owner_id) => {
                    let tenant = tenant_id_str(principal);
                    match crate::routes::http_client::resolve_owner_provider_target(
                        routes,
                        owner_id,
                        &tenant,
                        None,
                        None,
                        "transcription",
                    )
                    .await
                    {
                        Ok(target) => (
                            true,
                            vec![json!({"model": target.model_id, "mode": "endpoint"})],
                        ),
                        Err(_) => (false, Vec::new()),
                    }
                }
                None => (false, Vec::new()),
            };
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "available": available,
                    "models": models,
                    "maxBytes": audio_byte_cap(),
                    "maxDurationS": max_audio_duration_s(),
                }),
                request_id,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use http_body_util::BodyExt;
    use std::sync::Arc;

    struct StubStore;
    impl ApiStoragePort for StubStore {
        fn query(
            &self,
            _op: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
        fn command(
            &self,
            _op: &str,
            _payload: &Map<String, Value>,
            _cid: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
    }

    #[tokio::test]
    async fn lifecycle_approval_decide_persist_failure_omits_debug_formatting() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(data_dir.join("lifecycle_approvals.json")).unwrap();
        let routes = NativeRoutes::with_store(Arc::new(StubStore)).with_data_dir(&data_dir);
        let principal = crate::auth::local_admin_context();
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        headers.insert(
            http::header::HeaderName::from_static("sec-fetch-site"),
            http::HeaderValue::from_static("same-origin"),
        );

        let resp = handle(
            &routes,
            &Method::POST,
            "/api/v4/update/lifecycle-approvals/appr-1/decide",
            None,
            &headers,
            br#"{"approved":true}"#,
            None,
            Some(&principal),
            "req-appr-err",
        )
        .await
        .expect("matched lifecycle approval decide");
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&bytes);
        let tmp_str = tmp.path().to_string_lossy();
        assert!(!text.contains("Io("), "leaked Debug Io: {text}");
        assert!(!text.contains("Corrupt("), "leaked Debug Corrupt: {text}");
        assert!(!text.contains("os error"), "leaked os error: {text}");
        assert!(!text.contains(tmp_str.as_ref()), "leaked path: {text}");
    }

    struct EnvVarGuard {
        key: &'static str,
        prev: Option<String>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, val: &str) -> Self {
            let prev = std::env::var(key).ok();
            std::env::set_var(key, val);
            Self { key, prev }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            if let Some(prev) = &self.prev {
                std::env::set_var(self.key, prev);
            } else {
                std::env::remove_var(self.key);
            }
        }
    }

    fn padded_json(prefix: &str, suffix: &str, total_len: usize) -> String {
        let pad = "a".repeat(total_len - prefix.len() - suffix.len());
        format!("{prefix}{pad}{suffix}")
    }

    fn init_migration_markers(data_dir: &Path) {
        std::fs::create_dir_all(data_dir.join(MIGRATION_SOURCE_COPY_DIR)).unwrap();
        std::fs::create_dir_all(data_dir.join("tofudb-authority")).unwrap();
        std::fs::write(data_dir.join(MIGRATION_CHECKPOINT_NAME), "{}").unwrap();
        std::fs::write(
            data_dir
                .join(MIGRATION_SOURCE_COPY_DIR)
                .join(MIGRATION_SOURCE_COPY_NAME),
            "db",
        )
        .unwrap();
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed");
    }

    #[cfg(unix)]
    fn unblock_fifo_reader(fifo: &Path) {
        let _ = rustix::fs::open(
            fifo,
            rustix::fs::OFlags::WRONLY | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        );
    }

    #[cfg(unix)]
    fn run_sync_without_blocking<T: Send + 'static>(
        fifo: &Path,
        label: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(std::time::Duration::from_secs(2)) {
            Ok(val) => {
                let _ = handle.join();
                val
            }
            Err(_) => {
                unblock_fifo_reader(fifo);
                let _ = handle.join();
                panic!("{label} blocked on FIFO");
            }
        }
    }

    #[cfg(unix)]
    async fn run_async_without_blocking<T, F>(fifo: &Path, label: &str, fut: F) -> T
    where
        F: std::future::Future<Output = T>,
    {
        match tokio::time::timeout(std::time::Duration::from_secs(2), fut).await {
            Ok(val) => val,
            Err(_) => {
                unblock_fifo_reader(fifo);
                panic!("{label} blocked on FIFO");
            }
        }
    }

    async fn get_json(data_dir: &Path, path: &str) -> Value {
        let routes = NativeRoutes::with_store(Arc::new(StubStore)).with_data_dir(data_dir);
        let principal = crate::auth::local_admin_context();
        let resp = handle(
            &routes,
            &Method::GET,
            path,
            None,
            &HeaderMap::new(),
            &[],
            None,
            Some(&principal),
            "req-cs",
        )
        .await
        .expect("matched route");
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn bounded_nofollow_config_surface_reads_reject_oversize_symlink_and_fifo() {
        let _env = EnvVarGuard::set("TOFU_LIFECYCLE_RESTART_COOLDOWN", "600");
        let tmp = tempfile::tempdir().unwrap();
        let recent_ts = now_seconds();

        // Missing files preserve defaults.
        let empty_data = tmp.path().join("empty");
        init_migration_markers(&empty_data);
        let empty_job = read_resumable_migration_job(&empty_data).unwrap();
        assert_eq!(empty_job["progress"]["domain"], json!(""));
        assert_eq!(
            read_feishu_idle_state(&empty_data.join("config")).unwrap()["enabled"],
            json!(false)
        );
        assert_eq!(
            get_json(&empty_data, "/api/v4/private-hosts").await["data"]["hosts"],
            json!([])
        );
        assert_eq!(
            get_json(&empty_data, "/api/v4/update/lifecycle-approvals").await["data"]
                ["cooldownRemainingSec"],
            json!(0)
        );

        // Normal regular files load cleanly.
        let ok_data = tmp.path().join("ok");
        let ok_cfg = ok_data.join("config");
        init_migration_markers(&ok_data);
        std::fs::create_dir_all(&ok_cfg).unwrap();
        let prog_ok = ok_data.join(MIGRATION_PROGRESS_NAME);
        let sc_ok = ok_cfg.join("server_config.json");
        let hosts_ok = ok_cfg.join("private_hosts.json");
        let state_ok = ok_data.join("lifecycle_state.json");
        std::fs::write(&prog_ok, r#"{"domain":"conversations","rows":1,"total":2}"#).unwrap();
        std::fs::write(
            &sc_ok,
            r#"{"feishu":{"app_id":"cli_12345","app_secret":"secret"}}"#,
        )
        .unwrap();
        std::fs::write(&hosts_ok, r#"{"hosts":[{"host":"host.example.local"}]}"#).unwrap();
        std::fs::write(&state_ok, format!(r#"{{"last_restart_at":{recent_ts}}}"#)).unwrap();
        assert_eq!(
            read_resumable_migration_job(&ok_data).unwrap()["progress"]["domain"],
            json!("conversations")
        );
        assert_eq!(
            read_feishu_idle_state(&ok_cfg).unwrap()["enabled"],
            json!(true)
        );
        assert_eq!(
            get_json(&ok_data, "/api/v4/private-hosts").await["data"]["hosts"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(
            get_json(&ok_data, "/api/v4/update/lifecycle-approvals").await["data"]
                ["cooldownRemainingSec"]
                .as_i64()
                .unwrap()
                > 0
        );

        // Oversized (> MAX_NATIVE_JSON_BODY_BYTES) files fall back to defaults.
        let big_len = crate::MAX_NATIVE_JSON_BODY_BYTES + 1;
        let big_data = tmp.path().join("big");
        let big_cfg = big_data.join("config");
        init_migration_markers(&big_data);
        std::fs::create_dir_all(&big_cfg).unwrap();
        std::fs::write(
            big_data.join(MIGRATION_PROGRESS_NAME),
            padded_json(r#"{"domain":"conversations","pad":""#, r#""}"#, big_len),
        )
        .unwrap();
        std::fs::write(
            big_cfg.join("server_config.json"),
            padded_json(
                r#"{"feishu":{"app_id":"cli_12345","app_secret":"secret"},"pad":""#,
                r#""}"#,
                big_len,
            ),
        )
        .unwrap();
        std::fs::write(
            big_cfg.join("private_hosts.json"),
            padded_json(
                r#"{"hosts":[{"host":"host.example.local"}],"pad":""#,
                r#""}"#,
                big_len,
            ),
        )
        .unwrap();
        std::fs::write(
            big_data.join("lifecycle_state.json"),
            padded_json(
                &format!(r#"{{"last_restart_at":{recent_ts},"pad":""#),
                r#""}"#,
                big_len,
            ),
        )
        .unwrap();
        assert_eq!(
            read_resumable_migration_job(&big_data).unwrap()["progress"]["domain"],
            json!("")
        );
        assert_eq!(
            read_feishu_idle_state(&big_cfg).unwrap()["enabled"],
            json!(false)
        );
        assert_eq!(
            get_json(&big_data, "/api/v4/private-hosts").await["data"]["hosts"],
            json!([])
        );
        assert_eq!(
            get_json(&big_data, "/api/v4/update/lifecycle-approvals").await["data"]
                ["cooldownRemainingSec"],
            json!(0)
        );

        #[cfg(unix)]
        {
            let link_data = tmp.path().join("link");
            let link_cfg = link_data.join("config");
            init_migration_markers(&link_data);
            std::fs::create_dir_all(&link_cfg).unwrap();
            std::os::unix::fs::symlink(&prog_ok, link_data.join(MIGRATION_PROGRESS_NAME)).unwrap();
            std::os::unix::fs::symlink(&sc_ok, link_cfg.join("server_config.json")).unwrap();
            std::os::unix::fs::symlink(&hosts_ok, link_cfg.join("private_hosts.json")).unwrap();
            std::os::unix::fs::symlink(&state_ok, link_data.join("lifecycle_state.json")).unwrap();
            assert_eq!(
                read_resumable_migration_job(&link_data).unwrap()["progress"]["domain"],
                json!("")
            );
            assert_eq!(
                read_feishu_idle_state(&link_cfg).unwrap()["enabled"],
                json!(false)
            );
            assert_eq!(
                get_json(&link_data, "/api/v4/private-hosts").await["data"]["hosts"],
                json!([])
            );
            assert_eq!(
                get_json(&link_data, "/api/v4/update/lifecycle-approvals").await["data"]
                    ["cooldownRemainingSec"],
                json!(0)
            );

            let fifo_data = tmp.path().join("fifo");
            let fifo_cfg = fifo_data.join("config");
            init_migration_markers(&fifo_data);
            std::fs::create_dir_all(&fifo_cfg).unwrap();
            let prog_fifo = fifo_data.join(MIGRATION_PROGRESS_NAME);
            let sc_fifo = fifo_cfg.join("server_config.json");
            let hosts_fifo = fifo_cfg.join("private_hosts.json");
            let state_fifo = fifo_data.join("lifecycle_state.json");
            make_fifo(&prog_fifo);
            make_fifo(&sc_fifo);
            make_fifo(&hosts_fifo);
            make_fifo(&state_fifo);

            let fifo_data_bg = fifo_data.clone();
            assert_eq!(
                run_sync_without_blocking(&prog_fifo, "read_resumable_migration_job", move || {
                    read_resumable_migration_job(&fifo_data_bg).unwrap()
                })["progress"]["domain"],
                json!("")
            );
            let fifo_cfg_bg = fifo_cfg.clone();
            assert_eq!(
                run_sync_without_blocking(&sc_fifo, "read_feishu_idle_state", move || {
                    read_feishu_idle_state(&fifo_cfg_bg).unwrap()
                })["enabled"],
                json!(false)
            );
            assert_eq!(
                run_async_without_blocking(
                    &hosts_fifo,
                    "private_hosts.json",
                    get_json(&fifo_data, "/api/v4/private-hosts"),
                )
                .await["data"]["hosts"],
                json!([])
            );
            assert_eq!(
                run_async_without_blocking(
                    &state_fifo,
                    "lifecycle_state.json",
                    get_json(&fifo_data, "/api/v4/update/lifecycle-approvals"),
                )
                .await["data"]["cooldownRemainingSec"],
                json!(0)
            );
        }
    }
}
