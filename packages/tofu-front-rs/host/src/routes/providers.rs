//! Native Rust handlers for provider cell-probe status reads
//! (mirrors `routes/api_v1/providers.py:probe_provider_cells_status` +
//! `lib/provider/provider_probe.py:{probe_cache_path,normalize_probe_snapshot,align_probe_snapshot}`):
//! - `GET` / `HEAD` `/api/v4/providers/{provider_id}/probe-cells/status`
//!
//! Dynamic fallthrough invariant:
//! - If a `POST /api/v4/providers/{id}/probe-cells/start` was recently proxied,
//!   or the on-disk probe cache carries `status == "running"`, returns `None` so
//!   Python reads live `CELL_PROBE_TASKS` (and only Python terminalizes dead-process
//!   `"running"` snapshots).
//! - When no cache file exists (`{"status": "none"}`) or a terminal snapshot is
//!   persisted on disk, aligns credential columns against `model_routing.get`
//!   and serves directly in Rust.

use crate::auth::AuthContext;
use crate::routes::{
    percent_decode_segment, require_owner_id, sha1_hex, tenant_id_str, v4_bad_request,
    v4_conditional_read_response, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

const PROBE_SCHEMA_VERSION: i64 = 2;

fn match_provider_id(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/api/v4/providers/")?;
    let raw_id = rest.strip_suffix("/probe-cells/status")?;
    if raw_id.is_empty() || raw_id.contains('/') {
        return None;
    }
    percent_decode_segment(raw_id)
}

fn proof_by_surface(surface: &str) -> Option<&'static str> {
    match surface {
        "embeddings" => Some("embedding_vector"),
        "image_gen" => Some("image_payload"),
        "audio_tts" => Some("audio_bytes"),
        "audio_stt" => Some("transcription_payload"),
        "rerank" => Some("rerank_results"),
        _ => None,
    }
}

fn http_status_from_detail(detail: Option<&str>) -> Option<i64> {
    let text = detail?;
    let bytes = text.as_bytes();
    let needle = b"HTTP ";
    let mut i = 0;
    while i + needle.len() + 3 <= bytes.len() {
        if bytes[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            let digits = &bytes[i + needle.len()..i + needle.len() + 3];
            if digits.iter().all(|b| b.is_ascii_digit()) {
                let next_ok = i + needle.len() + 3 == bytes.len()
                    || !bytes[i + needle.len() + 3].is_ascii_digit();
                if next_ok {
                    if let Ok(code) = std::str::from_utf8(digits).unwrap_or("").parse::<i64>() {
                        return Some(code);
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn normalize_probe_snapshot(snapshot: &Map<String, Value>) -> Map<String, Value> {
    let version = snapshot
        .get("probe_schema_version")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        })
        .unwrap_or(1);
    let mut out = snapshot.clone();
    let mut cells_out = Map::new();
    if let Some(raw_cells) = snapshot.get("cells").and_then(Value::as_object) {
        for (key, original) in raw_cells {
            let Some(orig_obj) = original.as_object() else {
                continue;
            };
            let mut cell = orig_obj.clone();
            let detail_str = cell
                .get("detail")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let mut status = cell
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let http_status = match cell.get("http_status") {
                Some(Value::Number(n)) if !cell["http_status"].is_boolean() => n.as_i64(),
                _ => {
                    http_status_from_detail((!detail_str.is_empty()).then_some(detail_str.as_str()))
                }
            };
            if let Some(code) = http_status {
                cell.insert("http_status".to_owned(), Value::from(code));
            }
            if status == "ok" && http_status.is_some_and(|code| code >= 400) {
                let code = http_status.unwrap_or(400);
                status = if matches!(code, 400 | 409 | 415 | 422) {
                    "bad_request".to_owned()
                } else {
                    "error".to_owned()
                };
                cell.insert("status".to_owned(), Value::String(status.clone()));
                cell.insert("recommend_disable".to_owned(), Value::Bool(true));
                cell.remove("proof");
                let prefix = if detail_str.is_empty() {
                    format!("HTTP {code}")
                } else {
                    detail_str.clone()
                };
                cell.insert(
                    "detail".to_owned(),
                    Value::String(format!(
                        "{prefix} — legacy false-positive corrected; provider rejected the probe request"
                    )),
                );
            } else if status == "ok"
                && !cell
                    .get("proof")
                    .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
            {
                let surface = cell
                    .get("probe_surface")
                    .and_then(Value::as_str)
                    .unwrap_or("chat");
                if version < PROBE_SCHEMA_VERSION && (surface == "chat" || surface.is_empty()) {
                    cell.insert("status".to_owned(), Value::String("unverified".to_owned()));
                    cell.insert("recommend_disable".to_owned(), Value::Bool(false));
                    let prefix = if detail_str.is_empty() {
                        "HTTP 2xx"
                    } else {
                        detail_str.as_str()
                    };
                    cell.insert(
                        "detail".to_owned(),
                        Value::String(format!(
                            "{prefix} — legacy result did not validate generated content; re-test required"
                        )),
                    );
                } else if let Some(proof) = proof_by_surface(surface) {
                    cell.insert("proof".to_owned(), Value::String(proof.to_owned()));
                }
            }
            if cell.get("status").and_then(Value::as_str) == Some("rate_limited") {
                cell.insert("recommend_disable".to_owned(), Value::Bool(true));
            }
            if cell.get("deployment_enabled") == Some(&Value::Bool(false)) {
                cell.insert("recommend_disable".to_owned(), Value::Bool(false));
            }
            cells_out.insert(key.clone(), Value::Object(cell));
        }
    }

    let mut n_ok = 0usize;
    let mut n_disable = 0usize;
    let mut n_skipped = 0usize;
    let mut n_neutral = 0usize;
    for c in cells_out.values().filter_map(Value::as_object) {
        let st = c.get("status").and_then(Value::as_str).unwrap_or("");
        if st == "ok" {
            n_ok += 1;
        }
        if c.get("recommend_disable") == Some(&Value::Bool(true)) {
            n_disable += 1;
        }
        if st == "skipped" {
            n_skipped += 1;
        }
        if matches!(st, "not_logged_in" | "unverified") {
            n_neutral += 1;
        }
    }
    let failed = cells_out
        .len()
        .saturating_sub(n_ok)
        .saturating_sub(n_skipped)
        .saturating_sub(n_neutral);

    out.insert("cells".to_owned(), Value::Object(cells_out));
    out.insert(
        "probe_schema_version".to_owned(),
        Value::from(PROBE_SCHEMA_VERSION),
    );
    out.insert(
        "summary".to_owned(),
        json!({
            "ok": n_ok,
            "disable": n_disable,
            "skipped": n_skipped,
            "neutral": n_neutral,
            "failed": failed,
        }),
    );
    out
}

fn align_probe_snapshot(
    snapshot: &Map<String, Value>,
    credential_ids: &[String],
) -> Map<String, Value> {
    let recorded: Vec<String> = snapshot
        .get("credential_ids")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .collect()
        })
        .unwrap_or_default();

    let mut out = snapshot.clone();
    out.insert(
        "credential_ids".to_owned(),
        Value::Array(credential_ids.iter().cloned().map(Value::String).collect()),
    );
    if recorded.is_empty() {
        out.insert("cells".to_owned(), Value::Object(Map::new()));
        return normalize_probe_snapshot(&out);
    }

    let index_by_id: HashMap<&str, usize> = credential_ids
        .iter()
        .enumerate()
        .map(|(idx, cid)| (cid.as_str(), idx))
        .collect();

    let mut cells = Map::new();
    if let Some(raw_cells) = snapshot.get("cells").and_then(Value::as_object) {
        for (key, cell_val) in raw_cells {
            let Some(cell) = cell_val.as_object() else {
                continue;
            };
            let mut credential_id = cell
                .get("credential_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if credential_id.is_empty() {
                let pos_str = key.split("::").next().unwrap_or("");
                let Ok(position) = pos_str.parse::<usize>() else {
                    continue;
                };
                if position >= recorded.len() {
                    continue;
                }
                credential_id = recorded[position].clone();
            }
            let Some(&column) = index_by_id.get(credential_id.as_str()) else {
                continue;
            };
            let wire = cell
                .get("model_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| key.split_once("::").map(|(_, w)| w).unwrap_or(key))
                .to_owned();
            let mut moved = cell.clone();
            moved.insert("key_idx".to_owned(), Value::from(column as i64));
            moved.insert("credential_id".to_owned(), Value::String(credential_id));
            cells.insert(format!("{column}::{wire}"), Value::Object(moved));
        }
    }
    out.insert("cells".to_owned(), Value::Object(cells));
    normalize_probe_snapshot(&out)
}

async fn resolve_provider_credential_ids(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    provider_id: &str,
) -> Option<Vec<String>> {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_user_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
    let resp = routes.query("model_routing.get", payload).await.ok()?;
    let doc = resp.as_object()?.get("document")?.as_object()?;
    let accesses = doc.get("provider_accesses")?.as_array()?;
    let access_id = accesses
        .iter()
        .filter_map(Value::as_object)
        .find(|a| a.get("provider_id").and_then(Value::as_str) == Some(provider_id))
        .and_then(|a| a.get("provider_access_id").and_then(Value::as_str))?;
    let creds = doc.get("credentials")?.as_array()?;
    let ids: Vec<String> = creds
        .iter()
        .filter_map(Value::as_object)
        .filter(|c| c.get("provider_access_id").and_then(Value::as_str) == Some(access_id))
        .filter_map(|c| {
            c.get("credential_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    Some(ids)
}

pub async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !matches!(method, &Method::GET | &Method::HEAD) {
        return None;
    }
    let provider_id = match_provider_id(path)?;
    let Some(owner_user_id) = require_owner_id(principal) else {
        return Some(v4_bad_request(
            method,
            "caller has no repository owner identity",
            path,
            request_id,
        ));
    };

    if routes.has_recent_probe_cells_start() {
        return None;
    }

    let cache_key = format!("u{owner_user_id}_{provider_id}");
    let safe_hash = &sha1_hex(cache_key.as_bytes())[..16];
    let cache_path = routes
        .config_dir()
        .join("probe_cache")
        .join(format!("{safe_hash}.json"));

    let raw_cached = match std::fs::read_to_string(&cache_path) {
        Ok(text) => serde_json::from_str::<Value>(&text).ok(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return None,
    };

    let Some(Value::Object(cached_obj)) = raw_cached else {
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({ "status": "none" }),
            request_id,
        ));
    };

    // Never terminalize a `"running"` snapshot in Rust — Python checks live
    // `CELL_PROBE_TASKS` before deciding whether it was interrupted by restart.
    if cached_obj.get("status").and_then(Value::as_str) == Some("running") {
        return None;
    }

    let normalized = normalize_probe_snapshot(&cached_obj);
    let tenant = tenant_id_str(principal);
    let credential_ids =
        resolve_provider_credential_ids(routes, owner_user_id, &tenant, &provider_id).await;
    let aligned = match credential_ids {
        Some(ref ids) => align_probe_snapshot(&normalized, ids),
        None => normalized,
    };

    if aligned.get("cells").is_some_and(|v| !v.is_null()) {
        return Some(v4_conditional_read_response(
            method,
            headers,
            &Value::Object(aligned),
            request_id,
        ));
    }

    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({ "status": "none" }),
        request_id,
    ))
}
