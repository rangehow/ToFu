//! Native Rust handlers for provider cell-probe status reads
//! (mirrors `packages/tofu-front-rs/host/src/routes` +
//! `packages/tofu-model-routing/src:{probe_cache_path,normalize_probe_snapshot,align_probe_snapshot}`):
//! - `GET` / `HEAD` `/api/v4/providers/{provider_id}/probe-cells/status`
//!
//! A recently proxied probe may still have an upstream owner. Otherwise,
//! cached running probes can only be shown as interrupted, after matching
//! the caller's current roster. Terminal snapshots align cached credential
//! columns using model routing.

use crate::auth::AuthContext;
use crate::routes::database_panel::{read_regular_nofollow_to_string_bounded, BoundedReadError};
use crate::routes::fernet::{
    mark_model_routing_secrets_changed, open_bound_secret, seal_bound_secret,
};
use crate::routes::{
    is_strict_int, now_seconds, parse_json_body, percent_decode_segment, random_hex,
    require_owner_id, sha1_hex, tenant_id_str, v4_bad_request, v4_conditional_read_response,
    v4_conflict, v4_internal_error, v4_json_response, v4_not_found, v4_storage_problem,
    NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub(crate) const PROBE_SCHEMA_VERSION: i64 = 2;
pub(crate) const MODEL_ROUTING_SECRET_PURPOSE: &str = "model-routing-credential";
pub(crate) const MAX_MODEL_ROUTING_SECRET_BYTES: usize = 8192;
const LIVE_PROBE_REGISTRY_CAP: usize = 128;

pub(crate) fn probe_cache_key(owner_user_id: i64, provider_id: &str) -> String {
    format!("u{owner_user_id}_{provider_id}")
}

pub(crate) fn probe_cache_path(config_dir: &Path, cache_key: &str) -> PathBuf {
    let safe_hash = &sha1_hex(cache_key.as_bytes())[..16];
    config_dir
        .join("probe_cache")
        .join(format!("{safe_hash}.json"))
}

pub(crate) fn live_probe_registry() -> &'static Mutex<HashMap<String, Value>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, Value>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn live_probe_get(cache_key: &str) -> Option<Value> {
    let guard = live_probe_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.get(cache_key).cloned()
}

pub(crate) fn live_probe_set(cache_key: String, snapshot: Value) {
    let mut guard = live_probe_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !guard.contains_key(&cache_key) && guard.len() >= LIVE_PROBE_REGISTRY_CAP {
        if let Some(evict_key) = guard
            .iter()
            .min_by(|a, b| {
                let ta = a.1.get("started_at").and_then(Value::as_f64).unwrap_or(0.0);
                let tb = b.1.get("started_at").and_then(Value::as_f64).unwrap_or(0.0);
                ta.total_cmp(&tb)
            })
            .map(|(k, _)| k.clone())
        {
            guard.remove(&evict_key);
        }
    }
    guard.insert(cache_key, snapshot);
}

pub(crate) fn live_probe_update_if_started_at(
    cache_key: &str,
    started_at: f64,
    snapshot: Value,
) -> bool {
    let mut guard = live_probe_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let matches = guard
        .get(cache_key)
        .and_then(|v| v.get("started_at"))
        .and_then(Value::as_f64)
        .is_some_and(|ts| (ts - started_at).abs() < f64::EPSILON);
    if matches {
        guard.insert(cache_key.to_owned(), snapshot);
    }
    matches
}

pub(crate) fn live_probe_remove_if_started_at(cache_key: &str, started_at: f64) {
    let mut guard = live_probe_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let matches = guard
        .get(cache_key)
        .and_then(|v| v.get("started_at"))
        .and_then(Value::as_f64)
        .is_some_and(|ts| (ts - started_at).abs() < f64::EPSILON);
    if matches {
        guard.remove(cache_key);
    }
}

fn match_provider_id(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/api/v4/providers/")?;
    let raw_id = rest.strip_suffix("/probe-cells/status")?;
    if raw_id.is_empty() || raw_id.contains('/') {
        return None;
    }
    percent_decode_segment(raw_id)
}

fn match_credential_secret_path(path: &str) -> Option<(String, bool)> {
    let rest = path.strip_prefix("/api/v4/model-routing/credentials/")?;
    if let Some(raw_id) = rest.strip_suffix("/secret/reveal") {
        if !raw_id.is_empty() && !raw_id.contains('/') {
            return Some((percent_decode_segment(raw_id)?, true));
        }
    }
    if let Some(raw_id) = rest.strip_suffix("/secret") {
        if !raw_id.is_empty() && !raw_id.contains('/') {
            return Some((percent_decode_segment(raw_id)?, false));
        }
    }
    None
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    match match_credential_secret_path(path) {
        Some((_, true)) => *method == Method::POST,
        Some((_, false)) => *method == Method::PUT,
        None => false,
    }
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

pub(crate) fn normalize_probe_snapshot(snapshot: &Map<String, Value>) -> Map<String, Value> {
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

pub(crate) fn align_probe_snapshot(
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
    payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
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

#[inline(never)]
pub fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if path == "/api/v4/providers/catpaw/local-import" {
        if !matches!(*method, Method::GET | Method::HEAD) {
            return None;
        }
        return handle_catpaw_local_import_status(
            routes, method, path, headers, principal, request_id,
        )
        .await;
    }
    if let Some((credential_id, is_reveal)) = match_credential_secret_path(path) {
        if is_reveal && *method == Method::POST {
            return Some(
                handle_reveal_credential_secret(
                    routes,
                    method,
                    path,
                    &credential_id,
                    principal,
                    request_id,
                )
                .await,
            );
        }
        if !is_reveal && *method == Method::PUT {
            return handle_replace_credential_secret(
                routes,
                method,
                path,
                &credential_id,
                headers,
                body,
                principal,
                request_id,
            )
            .await;
        }
        return None;
    }
    if !matches!(method, &Method::GET | &Method::HEAD) {
        return None;
    }
    let provider_id = match_provider_id(path)?;
    handle_provider_probe_cells_status(
        routes,
        method,
        path,
        &provider_id,
        headers,
        principal,
        request_id,
    )
    .await
}

async fn handle_provider_probe_cells_status(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    provider_id: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_user_id) = require_owner_id(principal) else {
        return Some(v4_bad_request(
            method,
            "caller has no repository owner identity",
            path,
            request_id,
        ));
    };

    let cache_key = probe_cache_key(owner_user_id, provider_id);
    let tenant = tenant_id_str(principal);
    let credential_ids =
        resolve_provider_credential_ids(routes, owner_user_id, &tenant, provider_id).await;

    // Check active in-process probes BEFORE falling back to on-disk snapshots
    // so live running probes are never falsely reported as interrupted.
    if let Some(Value::Object(live_obj)) = live_probe_get(&cache_key) {
        let saved_roster = live_obj.get("credential_ids").and_then(Value::as_array);
        let owned_roster = credential_ids.as_ref().filter(|ids| !ids.is_empty());
        let owned_match = saved_roster
            .zip(owned_roster)
            .is_some_and(|(saved, owned)| {
                let owned_set: HashSet<&str> = owned.iter().map(String::as_str).collect();
                !saved.is_empty()
                    && saved
                        .iter()
                        .all(|id| id.as_str().is_some_and(|cid| owned_set.contains(cid)))
            });
        if live_obj.get("provider_id").and_then(Value::as_str) == Some(cache_key.as_str())
            && owned_match
        {
            let normalized = normalize_probe_snapshot(&live_obj);
            let aligned = match credential_ids {
                Some(ref ids) => align_probe_snapshot(&normalized, ids),
                None => normalized,
            };
            return Some(v4_conditional_read_response(
                method,
                headers,
                &Value::Object(aligned),
                request_id,
            ));
        }
    }

    let cache_path = probe_cache_path(&routes.config_dir(), &cache_key);
    let read_result = crate::spawn_blocking(move || {
        read_regular_nofollow_to_string_bounded(&cache_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
    })
    .await;
    let raw_cached = match read_result {
        Ok(Ok(text)) => serde_json::from_str::<Value>(&text).ok(),
        Ok(Err(BoundedReadError::NotFound)) => None,
        _ => {
            return Some(v4_conditional_read_response(
                method,
                headers,
                &json!({ "status": "none" }),
                request_id,
            ))
        }
    };

    let Some(Value::Object(cached_obj)) = raw_cached else {
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({ "status": "none" }),
            request_id,
        ));
    };

    if cached_obj.get("status").and_then(Value::as_str) == Some("running") {
        // The legacy filename binds the account but has no tenant. Require
        // the saved provider identity and exact credential roster from the
        // selected owner's model-routing authority before confirming a run.
        let saved_roster = cached_obj.get("credential_ids").and_then(Value::as_array);
        let owned_roster = credential_ids.as_ref().filter(|ids| !ids.is_empty());
        let same_roster = saved_roster
            .zip(owned_roster)
            .is_some_and(|(saved, owned)| {
                saved
                    .iter()
                    .map(Value::as_str)
                    .eq(owned.iter().map(|id| Some(id.as_str())))
            });
        let status = if cached_obj.get("provider_id").and_then(Value::as_str)
            == Some(cache_key.as_str())
            && same_roster
        {
            json!({
                "status": "error",
                "error": "The saved provider probe was interrupted and cannot be resumed.",
                "cells": {},
            })
        } else {
            json!({"status": "none"})
        };
        return Some(v4_conditional_read_response(
            method, headers, &status, request_id,
        ));
    }

    let normalized = normalize_probe_snapshot(&cached_obj);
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

async fn handle_catpaw_local_import_status(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_user_id) = require_owner_id(principal) else {
        return Some(v4_bad_request(
            method,
            "caller has no repository owner identity",
            path,
            request_id,
        ));
    };
    let tenant_id = tenant_id_str(principal);
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id));
    let (revision, connected, model_count) = match routes.query("model_routing.get", payload).await
    {
        Ok(Value::Null) => (0i64, false, 0usize),
        Ok(Value::Object(obj)) => {
            let rev = obj.get("revision").and_then(Value::as_i64).unwrap_or(0);
            let doc = obj.get("document").and_then(Value::as_object);
            let catpaw_provider_ids: Vec<&str> = doc
                .and_then(|d| d.get("providers"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_object)
                        .filter(|p| p.get("brand").and_then(Value::as_str) == Some("catpaw"))
                        .filter_map(|p| p.get("provider_id").and_then(Value::as_str))
                        .collect()
                })
                .unwrap_or_default();
            let access_id = doc
                .and_then(|d| d.get("provider_accesses"))
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter().filter_map(Value::as_object).find(|a| {
                        a.get("provider_id")
                            .and_then(Value::as_str)
                            .is_some_and(|pid| catpaw_provider_ids.contains(&pid))
                    })
                })
                .and_then(|a| a.get("provider_access_id").and_then(Value::as_str));
            let count = if let Some(aid) = access_id {
                doc.and_then(|d| d.get("offerings"))
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_object)
                            .filter(|o| {
                                o.get("provider_access_id").and_then(Value::as_str) == Some(aid)
                            })
                            .count()
                    })
                    .unwrap_or(0)
            } else {
                0
            };
            (rev, access_id.is_some(), count)
        }
        Ok(_) => (0, false, 0),
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "available": false,
            "connected": connected,
            "installed": false,
            "model_count": model_count,
            "revision": revision,
        }),
        request_id,
    ))
}

async fn handle_reveal_credential_secret(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    credential_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_user_id) = require_owner_id(principal) else {
        return v4_not_found(method, "Credential not found", path, request_id);
    };
    let tenant_id = tenant_id_str(principal);
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id.clone()));
    let authority = match routes.query("model_routing.get", payload).await {
        Ok(val) => val,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let cred = authority
        .as_object()
        .and_then(|o| o.get("document"))
        .and_then(Value::as_object)
        .and_then(|d| d.get("credentials"))
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .find(|c| c.get("credential_id").and_then(Value::as_str) == Some(credential_id))
        });
    let Some(cred) = cred else {
        return v4_not_found(method, "Credential not found", path, request_id);
    };
    let secret_ref = cred
        .get("secret_reference")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if secret_ref.starts_with("oauth_") {
        return v4_bad_request(method, "Credential secret not available", path, request_id);
    }
    if secret_ref.is_empty() {
        return v4_json_response(
            method,
            StatusCode::OK,
            &json!({ "credential_id": credential_id, "secret": "" }),
            request_id,
        );
    }
    let mut sec_payload = Map::new();
    sec_payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    sec_payload.insert("tenant_id".to_owned(), Value::String(tenant_id));
    sec_payload.insert(
        "secret_reference".to_owned(),
        Value::String(secret_ref.clone()),
    );
    let row = match routes.query("model_routing.secret.get", sec_payload).await {
        Ok(Value::Null) => {
            return v4_bad_request(
                method,
                "credential secret reference does not exist",
                path,
                request_id,
            );
        }
        Ok(Value::Object(obj)) => obj,
        Ok(_) => return v4_internal_error(method, "invalid secret row", path, request_id),
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let ciphertext = row
        .get("ciphertext")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let config_dir = routes.config_dir();
    let opened = crate::spawn_blocking(move || {
        open_bound_secret(
            &config_dir,
            &ciphertext,
            MODEL_ROUTING_SECRET_PURPOSE,
            owner_user_id,
            &secret_ref,
        )
    })
    .await;
    match opened {
        Ok(Ok(secret)) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({ "credential_id": credential_id, "secret": secret }),
            request_id,
        ),
        Ok(Err(msg)) => v4_internal_error(method, &msg, path, request_id),
        Err(err) => v4_internal_error(method, &err.to_string(), path, request_id),
    }
}

/// One sealed model-routing credential staged before its aggregate commit.
pub(crate) struct StagedModelRoutingSecret {
    pub reference: String,
    pub key_hint: String,
}

/// Seal and persist one plaintext credential under a fresh `mrs_` reference.
/// Callers commit the aggregate afterwards and delete the reference if the
/// commit is refused.
pub(crate) async fn stage_model_routing_secret(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    secret_val: &str,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Result<StagedModelRoutingSecret, Response<BoxBody>> {
    let rand_ref = match random_hex(16) {
        Ok(hash) => hash,
        Err(message) => return Err(v4_internal_error(method, &message, path, request_id)),
    };
    let new_ref = format!("mrs_{rand_ref}");
    let key_hint = tofu_model_routing::envelope::credential_secret_display_hint(secret_val);
    let config_dir = routes.config_dir();
    let seal_ref = new_ref.clone();
    let seal_val = secret_val.to_owned();
    let ciphertext = match crate::spawn_blocking(move || {
        seal_bound_secret(
            &config_dir,
            &seal_val,
            MODEL_ROUTING_SECRET_PURPOSE,
            owner_user_id,
            &seal_ref,
        )
    })
    .await
    {
        Ok(Ok(ciphertext)) => ciphertext,
        Ok(Err(message)) => return Err(v4_internal_error(method, &message, path, request_id)),
        Err(error) => {
            return Err(v4_internal_error(
                method,
                &error.to_string(),
                path,
                request_id,
            ))
        }
    };
    let suffix = random_hex(8).unwrap_or_else(|_| "0".to_owned());
    let mut put = Map::new();
    put.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    put.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
    put.insert(
        "secret_reference".to_owned(),
        Value::String(new_ref.clone()),
    );
    put.insert("ciphertext".to_owned(), Value::String(ciphertext));
    put.insert("key_hint".to_owned(), Value::String(key_hint.clone()));
    put.insert("updated_at".to_owned(), Value::from(now_seconds()));
    if let Err(error) = routes
        .command(
            "model_routing.secret.put",
            put,
            Some(format!("model_routing.secret.put:{new_ref}:{suffix}")),
        )
        .await
    {
        return Err(v4_storage_problem(method, &error, path, request_id, false));
    }
    Ok(StagedModelRoutingSecret {
        reference: new_ref,
        key_hint,
    })
}

async fn handle_replace_credential_secret(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    credential_id: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_user_id) = require_owner_id(principal) else {
        return Some(v4_not_found(
            method,
            "Credential not found",
            path,
            request_id,
        ));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["expected_revision", "secret"]),
    ) {
        Ok(map) => map,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let Some(expected) = parsed
        .get("expected_revision")
        .and_then(is_strict_int)
        .filter(|v| *v >= 0)
    else {
        return Some(v4_bad_request(
            method,
            "expected_revision must be a non-negative integer",
            path,
            request_id,
        ));
    };
    let Some(secret_raw) = parsed.get("secret").and_then(Value::as_str) else {
        return Some(v4_bad_request(
            method,
            "secret must be a string",
            path,
            request_id,
        ));
    };
    let secret_val = secret_raw.trim().to_owned();
    if secret_val.is_empty() || secret_val.len() > MAX_MODEL_ROUTING_SECRET_BYTES {
        return Some(v4_bad_request(
            method,
            "secret must be a non-empty string within 8192 bytes",
            path,
            request_id,
        ));
    }
    let tenant_id = tenant_id_str(principal);
    let mut get_payload = Map::new();
    get_payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    get_payload.insert("tenant_id".to_owned(), Value::String(tenant_id.clone()));
    let authority = match routes.query("model_routing.get", get_payload).await {
        Ok(val) => val,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let current_rev = authority
        .as_object()
        .and_then(|o| o.get("revision"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if current_rev != expected {
        return Some(v4_conflict(
            method,
            "model-routing revision changed",
            path,
            request_id,
        ));
    }
    let mut doc = match authority
        .as_object()
        .and_then(|o| o.get("document"))
        .cloned()
    {
        Some(Value::Object(d)) => d,
        _ => {
            return Some(v4_not_found(
                method,
                "Credential not found",
                path,
                request_id,
            ))
        }
    };
    let prior_ref = {
        let Some(creds) = doc.get("credentials").and_then(Value::as_array) else {
            return Some(v4_not_found(
                method,
                "Credential not found",
                path,
                request_id,
            ));
        };
        let Some(found) = creds
            .iter()
            .filter_map(Value::as_object)
            .find(|c| c.get("credential_id").and_then(Value::as_str) == Some(credential_id))
        else {
            return Some(v4_not_found(
                method,
                "Credential not found",
                path,
                request_id,
            ));
        };
        found
            .get("secret_reference")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let staged = match stage_model_routing_secret(
        routes,
        owner_user_id,
        &tenant_id,
        &secret_val,
        method,
        path,
        request_id,
    )
    .await
    {
        Ok(staged) => staged,
        Err(response) => return Some(response),
    };
    let new_ref = staged.reference;
    let key_hint = staged.key_hint;

    if let Some(creds) = doc.get_mut("credentials").and_then(Value::as_array_mut) {
        for row in creds.iter_mut() {
            if let Some(obj) = row.as_object_mut() {
                if obj.get("credential_id").and_then(Value::as_str) == Some(credential_id) {
                    obj.insert(
                        "secret_reference".to_owned(),
                        Value::String(new_ref.clone()),
                    );
                    obj.insert("key_hint".to_owned(), Value::String(key_hint.clone()));
                }
            }
        }
    }
    let commit_suffix = random_hex(8).unwrap_or_else(|_| "0".to_owned());
    let mut commit_payload = Map::new();
    commit_payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    commit_payload.insert("tenant_id".to_owned(), Value::String(tenant_id.clone()));
    commit_payload.insert("expected_revision".to_owned(), Value::from(expected));
    commit_payload.insert("document".to_owned(), Value::Object(doc));
    commit_payload.insert("updated_at".to_owned(), Value::from(now_seconds()));
    let committed = match routes
        .command(
            "model_routing.commit",
            commit_payload,
            Some(format!(
                "model_routing.commit:{owner_user_id}:{commit_suffix}"
            )),
        )
        .await
    {
        Ok(val) => val,
        Err(err) => {
            // Reclaim staged secret best-effort on CAS failure.
            let mut del = Map::new();
            del.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
            del.insert("tenant_id".to_owned(), Value::String(tenant_id));
            del.insert("secret_reference".to_owned(), Value::String(new_ref));
            let _ = routes
                .command("model_routing.secret.delete", del, None)
                .await;
            return Some(v4_storage_problem(method, &err, path, request_id, false));
        }
    };
    let next_rev = committed
        .as_object()
        .and_then(|o| o.get("revision"))
        .and_then(Value::as_i64)
        .unwrap_or(expected + 1);
    if !prior_ref.is_empty() && prior_ref != new_ref {
        let still_referenced = committed
            .as_object()
            .and_then(|o| o.get("document"))
            .and_then(Value::as_object)
            .and_then(|d| d.get("credentials"))
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter().filter_map(Value::as_object).any(|c| {
                    c.get("secret_reference").and_then(Value::as_str) == Some(prior_ref.as_str())
                })
            });
        if !still_referenced {
            let mut del = Map::new();
            del.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
            del.insert("tenant_id".to_owned(), Value::String(tenant_id));
            del.insert("secret_reference".to_owned(), Value::String(prior_ref));
            let _ = routes
                .command("model_routing.secret.delete", del, None)
                .await;
        }
    }
    let stamp_dir = routes.config_dir();
    let _ = crate::spawn_blocking(move || {
        mark_model_routing_secrets_changed(&stamp_dir, owner_user_id);
    })
    .await;
    routes.notify_model_routing_changed(owner_user_id);
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "credential_id": credential_id,
            "key_hint": key_hint,
            "revision": next_rev,
        }),
        request_id,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::local_admin_context;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use http_body_util::BodyExt;
    use std::sync::Arc;

    struct StubStore;
    impl ApiStoragePort for StubStore {
        fn query(&self, _: &str, _: &Map<String, Value>) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
        fn command(
            &self,
            _: &str,
            _: &Map<String, Value>,
            _: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({}))
        }
    }

    async fn read_probe_status(routes: &NativeRoutes, provider_id: &str) -> Value {
        let principal = local_admin_context();
        let path = format!("/api/v4/providers/{provider_id}/probe-cells/status");
        let resp = handle_provider_probe_cells_status(
            routes,
            &Method::GET,
            &path,
            provider_id,
            &HeaderMap::new(),
            Some(&principal),
            "req-probe-test",
        )
        .await
        .expect("probe status response");
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn probe_cache_read_rejects_symlink_and_oversized_and_preserves_normal() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(Arc::new(StubStore)).with_data_dir(tmp.path());
        std::fs::create_dir_all(routes.config_dir().join("probe_cache")).unwrap();

        let missing = read_probe_status(&routes, "prov-test-missing").await;
        assert_eq!(missing["data"]["status"], "none");

        let ok_id = "prov-test-normal";
        let ok_path = probe_cache_path(&routes.config_dir(), &probe_cache_key(1, ok_id));
        std::fs::write(
            &ok_path,
            r#"{"status":"done","probe_schema_version":2,"cells":{}}"#,
        )
        .unwrap();
        let ok_body = read_probe_status(&routes, ok_id).await;
        assert_eq!(ok_body["data"]["status"], "done");

        let big_id = "prov-test-big";
        let big_path = probe_cache_path(&routes.config_dir(), &probe_cache_key(1, big_id));
        let prefix = r#"{"status":"done","probe_schema_version":2,"cells":{},"pad":""#;
        let suffix = r#""}"#;
        let pad = "a".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - prefix.len() - suffix.len());
        std::fs::write(&big_path, format!("{prefix}{pad}{suffix}")).unwrap();
        let big_body = read_probe_status(&routes, big_id).await;
        assert_eq!(big_body["data"]["status"], "none");

        #[cfg(unix)]
        {
            let link_id = "prov-test-link";
            let link_path = probe_cache_path(&routes.config_dir(), &probe_cache_key(1, link_id));
            std::os::unix::fs::symlink(&ok_path, &link_path).unwrap();
            let link_body = read_probe_status(&routes, link_id).await;
            assert_eq!(link_body["data"]["status"], "none");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_cache_read_rejects_fifo_without_blocking() {
        use rustix::fs::{open, Mode, OFlags};
        use std::time::Duration;

        let tmp = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(Arc::new(StubStore)).with_data_dir(tmp.path());
        std::fs::create_dir_all(routes.config_dir().join("probe_cache")).unwrap();
        let fifo_id = "prov-test-fifo";
        let fifo = probe_cache_path(&routes.config_dir(), &probe_cache_key(1, fifo_id));
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed");

        let routes_bg = Arc::clone(&routes);
        let task = tokio::spawn(async move { read_probe_status(&routes_bg, fifo_id).await });
        match tokio::time::timeout(Duration::from_secs(2), task).await {
            Ok(joined) => {
                let body = joined.unwrap();
                assert_eq!(body["data"]["status"], "none");
            }
            Err(_) => {
                let _ = open(
                    &fifo,
                    OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
                panic!("handle_provider_probe_cells_status blocked on FIFO");
            }
        }
    }
}
