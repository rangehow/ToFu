//! Provider connectivity probing and background probe-cell execution handlers.

use super::{
    decrypt_credential_secret_from_store, extract_string_headers, is_valid_routing_identifier,
    load_authority_document, merge_header_pairs, DecryptedCredential,
};
use crate::routes::http_client::{request_bytes, ResolvedProviderTarget};
use crate::routes::llm_live::{build_upstream_chat_request, extract_completion_parts};
use crate::routes::providers::{
    align_probe_snapshot, live_probe_get, live_probe_remove_if_started_at, live_probe_set,
    live_probe_update_if_started_at, normalize_probe_snapshot, probe_cache_key, probe_cache_path,
    PROBE_SCHEMA_VERSION,
};
use crate::routes::{
    is_strict_int, now_seconds, parse_json_body, random_hex, update_json_file_atomic,
    v4_bad_request, v4_internal_error, v4_json_response, v4_not_found, v4_problem_with_code,
    NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::read_regular_nofollow_to_string_bounded;
use tokio::sync::Semaphore;

#[derive(Clone)]
struct ResolvedProbeTarget {
    wire_model_id: String,
    root_model_id: String,
    base_url: String,
    protocol: String,
    extra_headers: Vec<(String, String)>,
}

#[derive(Clone)]
struct ProbeCredentialSpec {
    credential_id: String,
    kind: String,
    secret_reference: String,
}

fn probe_validation_error(
    method: &Method,
    path: &str,
    request_id: &str,
    code: &str,
    detail: &str,
) -> Response<BoxBody> {
    v4_problem_with_code(
        method,
        StatusCode::BAD_REQUEST,
        code,
        detail,
        path,
        request_id,
    )
}

fn root_model_id_for_offering(offering: &Map<String, Value>, fallback_wire: &str) -> String {
    offering
        .get("model")
        .and_then(Value::as_object)
        .and_then(|m| m.get("model_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            offering
                .get("pending_model_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(fallback_wire)
        .to_owned()
}

pub(super) async fn flush_probe_snapshot(
    cache_path: PathBuf,
    snapshot: Value,
) -> Result<(), String> {
    crate::spawn_blocking(move || {
        update_json_file_atomic(&cache_path, json!({}), false, |_| {
            Ok::<_, ()>((Some(snapshot), ()))
        })
        .map_err(|err| format!("{err:?}"))
    })
    .await
    .map_err(|err| format!("probe snapshot task failed: {err}"))?
}

async fn read_cached_probe_snapshot(path: PathBuf) -> Option<Value> {
    crate::spawn_blocking(move || {
        read_regular_nofollow_to_string_bounded(&path, MAX_FRAME_BODY_BYTES)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    })
    .await
    .ok()
    .flatten()
}

async fn run_probe_cell(
    provider_id: &str,
    key_idx: usize,
    credential_id: &str,
    decrypted: Result<&DecryptedCredential, &str>,
    target: &ResolvedProbeTarget,
    timeout_secs: u64,
    attempts: u32,
) -> Map<String, Value> {
    let mut cell = Map::new();
    cell.insert("key_idx".to_owned(), Value::from(key_idx as i64));
    cell.insert(
        "credential_id".to_owned(),
        Value::String(credential_id.to_owned()),
    );
    cell.insert(
        "model_id".to_owned(),
        Value::String(target.wire_model_id.clone()),
    );
    cell.insert(
        "root_model_id".to_owned(),
        Value::String(target.root_model_id.clone()),
    );
    cell.insert("probe_surface".to_owned(), Value::String("chat".to_owned()));

    let cred = match decrypted {
        Ok(c) => c,
        Err(reason) => {
            let status = if reason.contains("oauth") {
                "not_logged_in"
            } else {
                "auth_error"
            };
            cell.insert("status".to_owned(), Value::String(status.to_owned()));
            cell.insert("detail".to_owned(), Value::String(reason.to_owned()));
            cell.insert(
                "recommend_disable".to_owned(),
                Value::Bool(status == "auth_error"),
            );
            return cell;
        }
    };

    let merged_headers = merge_header_pairs(&target.extra_headers, &cred.extra_headers);
    let api_key = if !cred.api_key.is_empty() {
        cred.api_key.clone()
    } else {
        cred.oauth.clone()
    };
    let resolved = ResolvedProviderTarget {
        model_id: target.root_model_id.clone(),
        wire_model: target.wire_model_id.clone(),
        provider_id: provider_id.to_owned(),
        base_url: target.base_url.clone(),
        protocol: target.protocol.clone(),
        api_key,
        extra_headers: merged_headers,
        paid_chat: None,
    };
    let messages = vec![json!({ "role": "user", "content": "Reply with OK" })];
    let (probe_url, probe_headers, probe_body) =
        build_upstream_chat_request(&resolved, &messages, None, false, Some(0.0), Some(8), None);

    let mut final_status = "error";
    let mut final_detail = String::new();
    let mut final_http: Option<i64> = None;
    let mut final_proof: Option<&'static str> = None;
    let mut recommend_disable = true;

    for attempt in 1..=attempts {
        match request_bytes(
            "POST",
            &probe_url,
            &probe_headers,
            Some(probe_body.clone()),
            timeout_secs,
            false,
            256 * 1024,
        )
        .await
        {
            Ok(resp) if (200..300).contains(&resp.status) => {
                final_http = Some(i64::from(resp.status));
                let parsed: Value = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
                if parsed.get("error").is_some_and(|e| !e.is_null()) {
                    final_status = "error";
                    final_detail = format!("HTTP {} — upstream error payload", resp.status);
                    recommend_disable = true;
                    break;
                }
                let (text, _, _) = extract_completion_parts(&target.protocol, &parsed);
                let has_reasoning = parsed
                    .get("choices")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|c| c.get("message"))
                    .and_then(|m| m.get("reasoning_content"))
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
                if !text.trim().is_empty() || has_reasoning {
                    final_status = "ok";
                    final_detail = "OK".to_owned();
                    final_proof = Some("generated_text");
                    recommend_disable = false;
                } else {
                    final_status = "error";
                    final_detail =
                        format!("HTTP {} — provider returned no generated text", resp.status);
                    recommend_disable = true;
                }
                break;
            }
            Ok(resp) if matches!(resp.status, 401 | 403) => {
                final_http = Some(i64::from(resp.status));
                final_status = "auth_error";
                final_detail = format!("HTTP {}", resp.status);
                recommend_disable = true;
                break;
            }
            Ok(resp) if resp.status == 404 => {
                final_http = Some(404);
                final_status = "not_found";
                final_detail = "HTTP 404".to_owned();
                recommend_disable = true;
                break;
            }
            Ok(resp) if matches!(resp.status, 400 | 422) => {
                final_http = Some(i64::from(resp.status));
                final_status = "bad_request";
                final_detail = format!("HTTP {}", resp.status);
                recommend_disable = true;
                break;
            }
            Ok(resp) if resp.status == 429 => {
                final_http = Some(429);
                final_status = "rate_limited";
                final_detail = "HTTP 429".to_owned();
                recommend_disable = true;
                if attempt < attempts {
                    tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt))).await;
                    continue;
                }
                break;
            }
            Ok(resp) if (500..=599).contains(&resp.status) => {
                final_http = Some(i64::from(resp.status));
                final_status = "error";
                final_detail = format!("HTTP {}", resp.status);
                recommend_disable = true;
                if attempt < attempts {
                    tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt))).await;
                    continue;
                }
                break;
            }
            Ok(resp) => {
                final_http = Some(i64::from(resp.status));
                final_status = "error";
                final_detail = format!("HTTP {}", resp.status);
                recommend_disable = true;
                break;
            }
            Err(err) if err.timed_out => {
                final_http = None;
                final_status = "timeout";
                final_detail = err.detail;
                recommend_disable = false;
                if attempt < attempts {
                    tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt))).await;
                    continue;
                }
                break;
            }
            Err(err) => {
                final_http = None;
                final_status = "error";
                final_detail = err.detail;
                recommend_disable = true;
                if attempt < attempts {
                    tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt))).await;
                    continue;
                }
                break;
            }
        }
    }

    cell.insert("status".to_owned(), Value::String(final_status.to_owned()));
    cell.insert("detail".to_owned(), Value::String(final_detail));
    cell.insert(
        "recommend_disable".to_owned(),
        Value::Bool(recommend_disable),
    );
    if let Some(code) = final_http {
        cell.insert("http_status".to_owned(), Value::from(code));
    }
    if let Some(proof) = final_proof {
        cell.insert("proof".to_owned(), Value::String(proof.to_owned()));
    }
    cell
}

pub(super) async fn handle_probe_cells_start(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
    owner: i64,
    tenant_id: &str,
    provider_id: &str,
) -> Response<BoxBody> {
    let parsed = match parse_json_body(body, headers, true, true, None) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };

    let attempts: u32 = match parsed.get("attempts") {
        None | Some(Value::Null) => 3,
        Some(val) => match is_strict_int(val).filter(|v| (1..=5).contains(v)) {
            Some(v) => v as u32,
            None => {
                return v4_bad_request(
                    method,
                    "attempts must be an integer between 1 and 5",
                    path,
                    request_id,
                )
            }
        },
    };
    let timeout_secs: u64 = match parsed.get("timeout") {
        None | Some(Value::Null) => 20,
        Some(val) if val.is_boolean() => {
            return v4_bad_request(
                method,
                "timeout must be a positive number up to 120 seconds",
                path,
                request_id,
            )
        }
        Some(val) => match val
            .as_f64()
            .filter(|v| v.is_finite() && *v > 0.0 && *v <= 120.0)
        {
            Some(v) => v.ceil().clamp(1.0, 120.0) as u64,
            None => {
                return v4_bad_request(
                    method,
                    "timeout must be a positive number up to 120 seconds",
                    path,
                    request_id,
                )
            }
        },
    };
    let force: bool = match parsed.get("force") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return v4_bad_request(method, "force must be a boolean", path, request_id),
    };

    let (_, current_document) =
        match load_authority_document(routes, method, path, request_id, owner, tenant_id).await {
            Ok(value) => value,
            Err(response) => return response,
        };
    let Some(doc_obj) = current_document.as_object() else {
        return v4_not_found(
            method,
            &format!("Provider '{provider_id}' not found"),
            path,
            request_id,
        );
    };
    let provider_found = doc_obj
        .get("providers")
        .and_then(Value::as_array)
        .is_some_and(|rows| {
            rows.iter()
                .filter_map(Value::as_object)
                .any(|p| p.get("provider_id").and_then(Value::as_str) == Some(provider_id))
        });
    let access_id = doc_obj
        .get("provider_accesses")
        .and_then(Value::as_array)
        .and_then(|rows| {
            rows.iter()
                .filter_map(Value::as_object)
                .find(|a| a.get("provider_id").and_then(Value::as_str) == Some(provider_id))
        })
        .and_then(|a| a.get("provider_access_id").and_then(Value::as_str))
        .map(str::to_owned);
    let (true, Some(access_id)) = (provider_found, access_id) else {
        return v4_not_found(
            method,
            &format!("Provider '{provider_id}' not found"),
            path,
            request_id,
        );
    };

    let saved_offerings: HashMap<&str, &Map<String, Value>> = doc_obj
        .get("offerings")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_object)
                .filter(|o| {
                    o.get("provider_access_id").and_then(Value::as_str) == Some(access_id.as_str())
                })
                .filter_map(|o| Some((o.get("offering_id")?.as_str()?, o)))
                .collect()
        })
        .unwrap_or_default();
    let saved_connections: HashMap<&str, &Map<String, Value>> = doc_obj
        .get("connections")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_object)
                .filter(|c| {
                    c.get("provider_access_id").and_then(Value::as_str) == Some(access_id.as_str())
                })
                .filter_map(|c| Some((c.get("connection_id")?.as_str()?, c)))
                .collect()
        })
        .unwrap_or_default();
    let saved_creds_ordered: Vec<&Map<String, Value>> = doc_obj
        .get("credentials")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_object)
                .filter(|c| {
                    c.get("provider_access_id").and_then(Value::as_str) == Some(access_id.as_str())
                })
                .collect()
        })
        .unwrap_or_default();
    let saved_creds_map: HashMap<&str, &Map<String, Value>> = saved_creds_ordered
        .iter()
        .filter_map(|c| Some((c.get("credential_id")?.as_str()?, *c)))
        .collect();

    let selected_creds: Vec<ProbeCredentialSpec> = match parsed.get("credential_ids") {
        Some(val) if !val.is_null() => {
            let Some(arr) = val.as_array() else {
                return probe_validation_error(
                    method,
                    path,
                    request_id,
                    "provider_probe_invalid_target",
                    "credential_ids must be an array of strings",
                );
            };
            if arr.is_empty() {
                return probe_validation_error(
                    method,
                    path,
                    request_id,
                    "provider_probe_empty_scope",
                    "credential_ids cannot be empty",
                );
            }
            if arr.len() > 128 {
                return probe_validation_error(
                    method,
                    path,
                    request_id,
                    "provider_probe_invalid_target",
                    "credential_ids exceeds the maximum of 128 entries",
                );
            }
            let mut seen = HashSet::new();
            let mut specs = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(cid) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    return probe_validation_error(
                        method,
                        path,
                        request_id,
                        "provider_probe_invalid_target",
                        "each credential_id must be a non-empty string",
                    );
                };
                if !seen.insert(cid.to_owned()) {
                    return probe_validation_error(
                        method,
                        path,
                        request_id,
                        "provider_probe_invalid_target",
                        "credential_ids must not contain duplicates",
                    );
                }
                let Some(cred_obj) = saved_creds_map.get(cid) else {
                    return probe_validation_error(
                        method,
                        path,
                        request_id,
                        "provider_probe_stale_selection",
                        "credential selection no longer matches the saved provider access",
                    );
                };
                specs.push(ProbeCredentialSpec {
                    credential_id: cid.to_owned(),
                    kind: cred_obj
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("api_key")
                        .to_owned(),
                    secret_reference: cred_obj
                        .get("secret_reference")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_owned(),
                });
            }
            specs
        }
        _ => {
            let specs: Vec<ProbeCredentialSpec> = saved_creds_ordered
                .iter()
                .filter_map(|c| {
                    let cid = c.get("credential_id")?.as_str()?.trim();
                    (!cid.is_empty()).then(|| ProbeCredentialSpec {
                        credential_id: cid.to_owned(),
                        kind: c
                            .get("kind")
                            .and_then(Value::as_str)
                            .unwrap_or("api_key")
                            .to_owned(),
                        secret_reference: c
                            .get("secret_reference")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_owned(),
                    })
                })
                .collect();
            if specs.is_empty() {
                return probe_validation_error(
                    method,
                    path,
                    request_id,
                    "provider_probe_empty_scope",
                    "provider has no saved credentials to probe",
                );
            }
            specs
        }
    };
    let credential_ids: Vec<String> = selected_creds
        .iter()
        .map(|c| c.credential_id.clone())
        .collect();

    let build_target = |offering_id: &str,
                        connection_id: &str,
                        wire_model_id: &str|
     -> Result<ResolvedProbeTarget, (&'static str, &'static str)> {
        if !is_valid_routing_identifier(wire_model_id) {
            return Err((
                "provider_probe_invalid_target",
                "target wire_model_id must be a non-empty printable string",
            ));
        }
        let Some(offering) = saved_offerings.get(offering_id) else {
            return Err((
                "provider_probe_stale_selection",
                "target offering_id no longer matches the saved provider access",
            ));
        };
        let Some(conn) = saved_connections.get(connection_id) else {
            return Err((
                "provider_probe_stale_selection",
                "target connection_id no longer matches the saved provider access",
            ));
        };
        let base_url = conn
            .get("base_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .trim_end_matches('/')
            .to_owned();
        if url::Url::parse(&base_url)
            .ok()
            .is_none_or(|u| !matches!(u.scheme(), "http" | "https"))
        {
            return Err((
                "provider_probe_invalid_target",
                "target connection does not have a usable http(s) base_url",
            ));
        }
        let protocol = conn
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or("openai")
            .trim()
            .to_ascii_lowercase();
        let extra_headers = extract_string_headers(conn, "extra_headers");
        Ok(ResolvedProbeTarget {
            wire_model_id: wire_model_id.to_owned(),
            root_model_id: root_model_id_for_offering(offering, wire_model_id),
            base_url,
            protocol,
            extra_headers,
        })
    };

    let targets: Vec<ResolvedProbeTarget> = match parsed.get("targets") {
        Some(val) if !val.is_null() => {
            let Some(arr) = val.as_array() else {
                return probe_validation_error(
                    method,
                    path,
                    request_id,
                    "provider_probe_invalid_target",
                    "targets must be an array",
                );
            };
            if arr.is_empty() {
                return probe_validation_error(
                    method,
                    path,
                    request_id,
                    "provider_probe_empty_scope",
                    "targets cannot be empty",
                );
            }
            if arr.len() > 1024 {
                return probe_validation_error(
                    method,
                    path,
                    request_id,
                    "provider_probe_invalid_target",
                    "targets exceeds the maximum of 1024 entries",
                );
            }
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(obj) = item.as_object() else {
                    return probe_validation_error(
                        method,
                        path,
                        request_id,
                        "provider_probe_invalid_target",
                        "each target must be an object",
                    );
                };
                let Some(oid) = obj
                    .get("offering_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return probe_validation_error(
                        method,
                        path,
                        request_id,
                        "provider_probe_invalid_target",
                        "target offering_id must be a non-empty string",
                    );
                };
                let Some(cid) = obj
                    .get("connection_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return probe_validation_error(
                        method,
                        path,
                        request_id,
                        "provider_probe_invalid_target",
                        "target connection_id must be a non-empty string",
                    );
                };
                let Some(wire) = obj
                    .get("wire_model_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return probe_validation_error(
                        method,
                        path,
                        request_id,
                        "provider_probe_invalid_target",
                        "target wire_model_id must be a non-empty string",
                    );
                };
                match build_target(oid, cid, wire) {
                    Ok(resolved) => out.push(resolved),
                    Err((code, detail)) => {
                        return probe_validation_error(method, path, request_id, code, detail)
                    }
                }
            }
            out
        }
        _ => {
            let mut out = Vec::new();
            if let Some(deployments) = doc_obj.get("deployments").and_then(Value::as_array) {
                for dep in deployments.iter().filter_map(Value::as_object) {
                    let oid = dep.get("offering_id").and_then(Value::as_str).unwrap_or("");
                    let cid = dep
                        .get("connection_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !saved_offerings.contains_key(oid) || !saved_connections.contains_key(cid) {
                        continue;
                    }
                    let wire = dep
                        .get("wire_model_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    if let Ok(resolved) = build_target(oid, cid, wire) {
                        out.push(resolved);
                    }
                }
            }
            if out.is_empty() {
                return probe_validation_error(
                    method,
                    path,
                    request_id,
                    "provider_probe_empty_scope",
                    "provider has no probeable deployments",
                );
            }
            out
        }
    };

    let mut has_only = false;
    let mut only_key_idxs: Option<HashSet<usize>> = None;
    let mut only_model_ids: Option<HashSet<String>> = None;
    if let Some(only_val) = parsed.get("only") {
        if !only_val.is_null() {
            let Some(only_obj) = only_val.as_object() else {
                return probe_validation_error(
                    method,
                    path,
                    request_id,
                    "provider_probe_invalid_target",
                    "only must be an object",
                );
            };
            has_only = true;
            if let Some(k_val) = only_obj.get("key_idxs") {
                if !k_val.is_null() {
                    let Some(arr) = k_val.as_array() else {
                        return probe_validation_error(
                            method,
                            path,
                            request_id,
                            "provider_probe_invalid_target",
                            "only.key_idxs must be an array",
                        );
                    };
                    let mut set = HashSet::with_capacity(arr.len());
                    for entry in arr {
                        let Some(idx) = is_strict_int(entry)
                            .and_then(|v| usize::try_from(v).ok())
                            .filter(|&v| v < credential_ids.len())
                        else {
                            return probe_validation_error(
                                method,
                                path,
                                request_id,
                                "provider_probe_invalid_target",
                                "only.key_idxs contains an out-of-range index",
                            );
                        };
                        set.insert(idx);
                    }
                    only_key_idxs = Some(set);
                }
            }
            if let Some(m_val) = only_obj.get("model_ids") {
                if !m_val.is_null() {
                    let Some(arr) = m_val.as_array() else {
                        return probe_validation_error(
                            method,
                            path,
                            request_id,
                            "provider_probe_invalid_target",
                            "only.model_ids must be an array",
                        );
                    };
                    let mut set = HashSet::with_capacity(arr.len());
                    for entry in arr {
                        let Some(mid) = entry.as_str().map(str::trim).filter(|s| !s.is_empty())
                        else {
                            return probe_validation_error(
                                method,
                                path,
                                request_id,
                                "provider_probe_invalid_target",
                                "only.model_ids entries must be non-empty strings",
                            );
                        };
                        set.insert(mid.to_owned());
                    }
                    only_model_ids = Some(set);
                }
            }
        }
    }

    let mut valid_grid_keys: HashSet<String> = HashSet::new();
    let mut scoped_work: Vec<(usize, usize)> = Vec::new();
    let mut scoped_keys: HashSet<String> = HashSet::new();
    for key_idx in 0..credential_ids.len() {
        for (target_idx, target) in targets.iter().enumerate() {
            let cell_key = format!("{key_idx}::{}", target.wire_model_id);
            valid_grid_keys.insert(cell_key.clone());
            let key_ok = only_key_idxs
                .as_ref()
                .is_none_or(|set| set.contains(&key_idx));
            let model_ok = only_model_ids.as_ref().is_none_or(|set| {
                set.contains(&target.wire_model_id) || set.contains(&target.root_model_id)
            });
            if key_ok && model_ok && scoped_keys.insert(cell_key) {
                scoped_work.push((key_idx, target_idx));
            }
        }
    }
    if scoped_work.is_empty() {
        return probe_validation_error(
            method,
            path,
            request_id,
            "provider_probe_empty_scope",
            "probe scope matched zero cells",
        );
    }

    let cache_key = probe_cache_key(owner, provider_id);
    let cache_path = probe_cache_path(&routes.config_dir(), &cache_key);
    let force_clear = force && !has_only;

    if !force && !has_only {
        if let Some(Value::Object(existing)) = live_probe_get(&cache_key) {
            let owned_match = existing
                .get("credential_ids")
                .and_then(Value::as_array)
                .is_some_and(|saved| {
                    !saved.is_empty()
                        && saved.iter().all(|id| {
                            id.as_str()
                                .is_some_and(|cid| saved_creds_map.contains_key(cid))
                        })
                });
            if existing.get("status").and_then(Value::as_str) == Some("running") && owned_match {
                return v4_json_response(
                    method,
                    StatusCode::OK,
                    &Value::Object(existing),
                    request_id,
                );
            }
        }
    }

    let mut preserved_cells = Map::new();
    if !force_clear {
        let prior_raw = match live_probe_get(&cache_key) {
            Some(val) => Some(val),
            None => read_cached_probe_snapshot(cache_path.clone()).await,
        };
        if let Some(Value::Object(prior_obj)) = prior_raw {
            let aligned = align_probe_snapshot(&prior_obj, &credential_ids);
            if let Some(prior_cells) = aligned.get("cells").and_then(Value::as_object) {
                for (k, v) in prior_cells {
                    if !valid_grid_keys.contains(k) {
                        continue;
                    }
                    if has_only && scoped_keys.contains(k) {
                        continue;
                    }
                    preserved_cells.insert(k.clone(), v.clone());
                }
            }
        }
    }

    let cells_to_probe: Vec<(usize, usize)> = if has_only || force_clear {
        scoped_work
    } else {
        scoped_work
            .into_iter()
            .filter(|&(key_idx, target_idx)| {
                let key = format!("{key_idx}::{}", targets[target_idx].wire_model_id);
                !preserved_cells.contains_key(&key)
            })
            .collect()
    };

    let started_at = now_seconds();
    let total = preserved_cells.len() + cells_to_probe.len();
    let done_count = preserved_cells.len();
    let is_immediate_done = cells_to_probe.is_empty();

    let mut snapshot_map = Map::new();
    snapshot_map.insert(
        "probe_schema_version".to_owned(),
        Value::from(PROBE_SCHEMA_VERSION),
    );
    snapshot_map.insert("provider_id".to_owned(), Value::String(cache_key.clone()));
    snapshot_map.insert(
        "credential_ids".to_owned(),
        Value::Array(credential_ids.iter().cloned().map(Value::String).collect()),
    );
    snapshot_map.insert(
        "status".to_owned(),
        Value::String(if is_immediate_done { "done" } else { "running" }.to_owned()),
    );
    snapshot_map.insert("started_at".to_owned(), Value::from(started_at));
    snapshot_map.insert(
        "finished_at".to_owned(),
        if is_immediate_done {
            Value::from(started_at)
        } else {
            Value::Null
        },
    );
    snapshot_map.insert("total".to_owned(), Value::from(total as i64));
    snapshot_map.insert("done_count".to_owned(), Value::from(done_count as i64));
    snapshot_map.insert("attempts".to_owned(), Value::from(i64::from(attempts)));
    snapshot_map.insert("cells".to_owned(), Value::Object(preserved_cells));
    snapshot_map.insert("error".to_owned(), Value::Null);
    let initial_snapshot = normalize_probe_snapshot(&snapshot_map);

    if let Err(err) =
        flush_probe_snapshot(cache_path.clone(), Value::Object(initial_snapshot.clone())).await
    {
        return v4_internal_error(
            method,
            &format!("Could not persist probe snapshot: {err}"),
            path,
            request_id,
        );
    }

    if is_immediate_done {
        return v4_json_response(
            method,
            StatusCode::OK,
            &Value::Object(initial_snapshot),
            request_id,
        );
    }

    live_probe_set(cache_key.clone(), Value::Object(initial_snapshot.clone()));

    let store_arc = routes.store_arc();
    let config_dir = routes.config_dir();
    let tenant_owned = tenant_id.to_owned();
    let provider_owned = provider_id.to_owned();
    let worker_snapshot = Arc::new(tokio::sync::Mutex::new(initial_snapshot.clone()));
    let worker_cache_key = cache_key.clone();
    let worker_cache_path = cache_path.clone();
    let targets_arc = Arc::new(targets);
    let creds_arc = Arc::new(selected_creds);

    crate::spawn_task(async move {
        let mut decrypted_by_idx: Vec<Result<DecryptedCredential, String>> =
            Vec::with_capacity(creds_arc.len());
        for spec in creds_arc.iter() {
            if spec.secret_reference.starts_with("oauth_") {
                decrypted_by_idx.push(Err("oauth credential requires active login".to_owned()));
            } else {
                let res = decrypt_credential_secret_from_store(
                    Arc::clone(&store_arc),
                    config_dir.clone(),
                    owner,
                    tenant_owned.clone(),
                    spec.kind.clone(),
                    spec.secret_reference.clone(),
                )
                .await;
                decrypted_by_idx.push(res);
            }
        }
        let decrypted_arc = Arc::new(decrypted_by_idx);
        let semaphore = Arc::new(Semaphore::new(4));
        let flush_lock = Arc::new(tokio::sync::Mutex::new(()));
        let mut handles = Vec::with_capacity(cells_to_probe.len());

        for (key_idx, target_idx) in cells_to_probe {
            let sem = Arc::clone(&semaphore);
            let snapshot_lock = Arc::clone(&worker_snapshot);
            let disk_lock = Arc::clone(&flush_lock);
            let decrypted = Arc::clone(&decrypted_arc);
            let targets = Arc::clone(&targets_arc);
            let creds = Arc::clone(&creds_arc);
            let provider = provider_owned.clone();
            let ckey = worker_cache_key.clone();
            let cpath = worker_cache_path.clone();

            handles.push(crate::spawn_task(async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    return;
                };
                let target = &targets[target_idx];
                let cred_id = &creds[key_idx].credential_id;
                let cred_ref = match &decrypted[key_idx] {
                    Ok(c) => Ok(c),
                    Err(msg) => Err(msg.as_str()),
                };
                let cell = run_probe_cell(
                    &provider,
                    key_idx,
                    cred_id,
                    cred_ref,
                    target,
                    timeout_secs,
                    attempts,
                )
                .await;
                let cell_key = format!("{key_idx}::{}", target.wire_model_id);
                let still_active = {
                    let mut guard = snapshot_lock.lock().await;
                    if let Some(cells) = guard.get_mut("cells").and_then(Value::as_object_mut) {
                        cells.insert(cell_key, Value::Object(cell));
                        let done = cells.len() as i64;
                        guard.insert("done_count".to_owned(), Value::from(done));
                    }
                    let normalized = normalize_probe_snapshot(&guard);
                    *guard = normalized.clone();
                    live_probe_update_if_started_at(&ckey, started_at, Value::Object(normalized))
                };
                if still_active {
                    let _disk_guard = disk_lock.lock().await;
                    let latest = {
                        let guard = snapshot_lock.lock().await;
                        Value::Object(guard.clone())
                    };
                    let _ = flush_probe_snapshot(cpath, latest).await;
                }
            }));
        }

        for handle in handles {
            let _ = handle.await;
        }

        let final_snapshot = {
            let mut guard = worker_snapshot.lock().await;
            guard.insert("status".to_owned(), Value::String("done".to_owned()));
            guard.insert("finished_at".to_owned(), Value::from(now_seconds()));
            let done = guard
                .get("cells")
                .and_then(Value::as_object)
                .map_or(0, Map::len) as i64;
            guard.insert("done_count".to_owned(), Value::from(done));
            let normalized = normalize_probe_snapshot(&guard);
            *guard = normalized.clone();
            Value::Object(normalized)
        };
        if live_probe_update_if_started_at(&worker_cache_key, started_at, final_snapshot.clone()) {
            let _ = flush_probe_snapshot(worker_cache_path, final_snapshot).await;
            live_probe_remove_if_started_at(&worker_cache_key, started_at);
        }
    });

    v4_json_response(
        method,
        StatusCode::OK,
        &Value::Object(initial_snapshot),
        request_id,
    )
}

pub(super) fn probe_creator_and_model(raw: &str) -> (String, String) {
    let raw = raw.trim();
    // Google's Gemini OpenAI-compatible `/v1beta/openai/models` endpoint prefixes
    // every model id with `models/` (e.g. `models/gemini-2.5-flash`). Strip that
    // transport namespace instead of manufacturing a bogus `models` creator.
    if let Some(model) = raw
        .strip_prefix("models/")
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        let lower = model.to_ascii_lowercase();
        let creator = if lower.starts_with("gemini")
            || lower.starts_with("gemma")
            || lower.starts_with("imagen")
            || lower.starts_with("veo")
            || lower.starts_with("embedding-")
            || lower.starts_with("text-embedding-")
        {
            "google"
        } else {
            "custom"
        };
        return (creator.to_owned(), model.to_owned());
    }
    if let Some((creator, model)) = raw.split_once('/') {
        let creator = creator.trim();
        let model = model.trim();
        if !creator.is_empty() && !model.is_empty() {
            return (creator.to_owned(), model.to_owned());
        }
    }
    ("custom".to_owned(), raw.to_owned())
}

/// Probe one OpenAI-compatible `/models` endpoint and compile a secret-free
/// v2 provider bundle. The placeholder credential lets the caller attach the
/// probed API key; a keyless caller drops it before create.
pub(super) async fn probe_provider_bundle(
    method: &Method,
    path: &str,
    request_id: &str,
    current_document: &Value,
    parsed: &Map<String, Value>,
) -> Result<Value, Response<BoxBody>> {
    let base_url = parsed
        .get("base_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if base_url.is_empty() {
        return Err(v4_bad_request(
            method,
            "base_url is required",
            path,
            request_id,
        ));
    }
    let parsed_url = match url::Url::parse(base_url) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => url,
        _ => {
            return Err(v4_bad_request(
                method,
                "base_url must be an http(s) URL",
                path,
                request_id,
            ))
        }
    };
    let api_key = parsed
        .get("api_key")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let models_url = format!("{}/models", base_url.trim_end_matches('/'));
    let mut headers = vec![("Accept".to_owned(), "application/json".to_owned())];
    if !api_key.is_empty() {
        headers.push(("Authorization".to_owned(), format!("Bearer {api_key}")));
    }
    let response = match crate::routes::http_client::request_bytes(
        "GET",
        &models_url,
        &headers,
        None,
        20,
        true,
        4 * 1024 * 1024,
    )
    .await
    {
        Ok(response) => response,
        Err(error) => {
            return Err(v4_bad_request(
                method,
                &format!("provider probe failed: {}", error.detail),
                path,
                request_id,
            ))
        }
    };
    if !(200..300).contains(&response.status) {
        return Err(v4_bad_request(
            method,
            &format!("provider probe returned HTTP {}", response.status),
            path,
            request_id,
        ));
    }
    let payload: Value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
    let listed: Vec<Value> = payload
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| payload.get("models").and_then(Value::as_array))
        .cloned()
        .or_else(|| payload.as_array().cloned())
        .unwrap_or_default();
    let mut listed_rows: Vec<(String, Value)> = Vec::new();
    for row in &listed {
        let raw = row
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| row.get("model").and_then(Value::as_str))
            .or_else(|| row.get("name").and_then(Value::as_str))
            .or_else(|| row.as_str());
        let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
            continue;
        };
        if !listed_rows.iter().any(|(existing, _)| existing == raw) {
            listed_rows.push((raw.to_owned(), row.clone()));
        }
    }
    if listed_rows.is_empty() {
        return Err(v4_bad_request(
            method,
            "provider probe returned no models",
            path,
            request_id,
        ));
    }
    let mut known: std::collections::HashMap<&str, &Map<String, Value>> =
        std::collections::HashMap::new();
    let mut known_lower: std::collections::HashMap<String, &Map<String, Value>> =
        std::collections::HashMap::new();
    if let Some(models) = current_document.get("models").and_then(Value::as_array) {
        for model in models.iter().filter_map(Value::as_object) {
            if let Some(model_id) = model.get("model_id").and_then(Value::as_str) {
                known.insert(model_id, model);
                known_lower
                    .entry(model_id.to_ascii_lowercase())
                    .or_insert(model);
            }
        }
    }
    let active_overlay = tofu_model_routing::catalog_overlay::active_catalog_overlay();
    let provider_id = format!(
        "custom_{}",
        random_hex(6).unwrap_or_else(|_| "probe".to_owned())
    );
    let provider_access_id = format!(
        "pa_{}",
        random_hex(8).unwrap_or_else(|_| "probe".to_owned())
    );
    let connection_id = format!(
        "conn_{}",
        random_hex(8).unwrap_or_else(|_| "probe".to_owned())
    );
    let credential_id = format!(
        "cred_{}",
        random_hex(8).unwrap_or_else(|_| "probe".to_owned())
    );
    let is_google_gemini = parsed_url
        .host_str()
        .is_some_and(|h| h.eq_ignore_ascii_case("generativelanguage.googleapis.com"));
    let provider_name = parsed
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if is_google_gemini {
                "Google Gemini".to_owned()
            } else {
                parsed_url
                    .host_str()
                    .unwrap_or("Custom provider")
                    .to_owned()
            }
        });
    let provider_brand = if is_google_gemini {
        "google"
    } else {
        "generic"
    };
    let mut creators = Vec::new();
    let mut models = Vec::new();
    let mut seen_creators = std::collections::HashSet::new();
    let mut offerings = Vec::new();
    let mut deployments = Vec::new();
    let mut authorized_models = Vec::new();
    let mut seen_authorized = std::collections::HashSet::new();
    for (raw_model_id, raw_row) in &listed_rows {
        let upstream =
            tofu_model_routing::upstream_metadata::extract_upstream_model_metadata(raw_row);
        let upstream_prov = upstream.as_ref().map_or("unverified", |u| u.provenance());
        let (creator_id, model_id) = probe_creator_and_model(raw_model_id);
        let stripped = tofu_model_routing::creator_identity::strip_routing_decoration(raw_model_id);
        let stripped_tier =
            tofu_model_routing::creator_identity::strip_channel_tier_suffix(&stripped);
        let existing = known
            .get(model_id.as_str())
            .or_else(|| known.get(raw_model_id.as_str()))
            .copied()
            .or_else(|| known_lower.get(&model_id.to_ascii_lowercase()).copied())
            .or_else(|| known_lower.get(&stripped.to_ascii_lowercase()).copied())
            .or_else(|| {
                known_lower
                    .get(&stripped_tier.to_ascii_lowercase())
                    .copied()
            });
        let overlay_match = if existing.is_none() {
            active_overlay.as_ref().and_then(|ov| {
                ov.resolve_mapped_identity(raw_model_id, None)
                    .and_then(|(c, m)| ov.models.get(&(c, m)))
                    .or_else(|| ov.lookup_model(&creator_id, &model_id))
                    .or_else(|| ov.lookup_model(&creator_id, stripped_tier))
            })
        } else {
            None
        };
        let (creator_id, model_id, capabilities, context_window, provenance) = if let Some(row) =
            existing
        {
            let prov = if row.get("registration_state").and_then(Value::as_str) == Some("ready") {
                "official_catalog"
            } else {
                upstream_prov
            };
            (
                row.get("creator_id")
                    .and_then(Value::as_str)
                    .unwrap_or(&creator_id)
                    .to_owned(),
                row.get("model_id")
                    .and_then(Value::as_str)
                    .unwrap_or(&model_id)
                    .to_owned(),
                row.get("capabilities")
                    .cloned()
                    .unwrap_or_else(|| json!(["text"])),
                row.get("context_window")
                    .and_then(Value::as_i64)
                    .filter(|value| *value > 0)
                    .unwrap_or_else(|| {
                        upstream
                            .as_ref()
                            .and_then(|u| u.context_window)
                            .unwrap_or(128_000)
                    }),
                prov,
            )
        } else if let Some(ov_model) = overlay_match.and_then(Value::as_object) {
            let cid = ov_model
                .get("creator_id")
                .and_then(Value::as_str)
                .unwrap_or(&creator_id)
                .to_owned();
            let mid = ov_model
                .get("model_id")
                .and_then(Value::as_str)
                .unwrap_or(&model_id)
                .to_owned();
            let caps_val = ov_model
                .get("capabilities")
                .cloned()
                .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
                .unwrap_or_else(|| json!(["text"]));
            let ctx = ov_model
                .get("context_window")
                .and_then(Value::as_i64)
                .filter(|&v| v > 0)
                .unwrap_or(128_000);
            if seen_creators.insert(cid.clone()) {
                creators.push(json!({
                    "creator_id": cid,
                    "name": cid,
                }));
            }
            models.push(Value::Object(ov_model.clone()));
            (cid, mid, caps_val, ctx, "official_catalog")
        } else {
            let caps_val = upstream
                .as_ref()
                .filter(|u| !u.capabilities.is_empty())
                .map(|u| {
                    Value::Array(
                        u.capabilities
                            .iter()
                            .map(|c| Value::String(c.clone()))
                            .collect(),
                    )
                })
                .unwrap_or_else(|| json!(["text"]));
            let ctx = upstream
                .as_ref()
                .and_then(|u| u.context_window)
                .unwrap_or(128_000);
            if seen_creators.insert(creator_id.clone()) {
                creators.push(json!({"creator_id": creator_id, "name": creator_id}));
            }
            let display_name = upstream
                .as_ref()
                .and_then(|u| u.display_name.clone())
                .unwrap_or_else(|| model_id.clone());
            let mut mobj = json!({
                "creator_id": creator_id,
                "model_id": model_id,
                "display_name": display_name,
                "capabilities": caps_val.clone(),
                "context_window": ctx,
                "quality_rank": 0.5,
                "metadata_provenance": upstream_prov,
            });
            if let Some(max_out) = upstream.as_ref().and_then(|u| u.max_output_tokens) {
                mobj["max_output_tokens"] = json!(max_out);
            }
            if let Some(prof) = upstream.as_ref().and_then(|u| u.inference_profile.as_ref()) {
                mobj["inference_profile"] = prof.clone();
            }
            models.push(mobj);
            (creator_id, model_id, caps_val, ctx, upstream_prov)
        };
        if seen_authorized.insert((creator_id.clone(), model_id.clone())) {
            authorized_models.push(json!({
                "creator_id": creator_id,
                "model_id": model_id,
            }));
        }
        let offering_id = format!(
            "off_{}",
            random_hex(8).unwrap_or_else(|_| "probe".to_owned())
        );
        let mut offering = json!({
            "offering_id": offering_id,
            "provider_access_id": provider_access_id,
            "model": {"creator_id": creator_id, "model_id": model_id},
            "capabilities": capabilities,
            "context_window": context_window,
            "identity_state": "confirmed",
            "metadata_provenance": provenance,
            "enabled": true,
        });
        if let Some(ref u) = upstream {
            if let Some(max_out) = u.max_output_tokens {
                offering["max_output_tokens"] = json!(max_out);
            }
            if let Some(ref ap) = u.actual_pricing {
                offering["actual_pricing"] = ap.clone();
            }
            if let Some(ref dname) = u.display_name {
                offering["upstream_display_name"] = json!(dname);
            }
            if let Some(ref prof) = u.inference_profile {
                if provenance != "official_catalog" {
                    offering["inference_profile"] = prof.clone();
                }
            }
        }
        offerings.push(offering);
        deployments.push(json!({
            "deployment_id": format!("dep_{}", random_hex(8).unwrap_or_else(|_| "probe".to_owned())),
            "offering_id": offering_id,
            "connection_id": connection_id,
            "wire_model_id": raw_model_id,
            "identity_confidence": "high",
            "probe_status": "unprobed",
            "enabled": true,
        }));
    }
    let objects = offerings.len();
    Ok(json!({
        "provider_bundle": {
            "provider": {
                "provider_id": provider_id,
                "name": provider_name,
                "brand": provider_brand,
                "scope": "owner",
            },
            "provider_access": {
                "provider_access_id": provider_access_id,
                "provider_id": provider_id,
                "enabled": true,
                "quota_policy": {},
            },
            "connections": [{
                "connection_id": connection_id,
                "provider_access_id": provider_access_id,
                "base_url": base_url.trim_end_matches('/'),
                "protocol": "openai",
                "enabled": true,
                "priority": 0,
                "extra_headers": {},
            }],
            "credentials": [{
                "credential_id": credential_id,
                "provider_access_id": provider_access_id,
                "kind": "api_key",
                "secret_reference": "",
                "key_hint": "",
                "enabled": true,
                "authorization": {
                    "connection_ids": [connection_id],
                    "models": authorized_models,
                },
                "quota_policy": {},
            }],
            "offerings": offerings,
            "deployments": deployments,
            "creators": creators,
            "models": models,
        },
        "listed_model_count": listed_rows.len(),
        "model_count": objects,
    }))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn probe_cache_snapshot_reads_are_bounded_and_nofollow() {
        let tmp = tempfile::tempdir().unwrap();
        let valid = tmp.path().join("valid.json");
        std::fs::write(&valid, r#"{"cells":{},"status":"done"}"#).unwrap();
        assert!(read_cached_probe_snapshot(valid.clone()).await.is_some());

        let link = tmp.path().join("link.json");
        std::os::unix::fs::symlink(&valid, &link).unwrap();
        assert!(read_cached_probe_snapshot(link).await.is_none());

        let mut big = r#"{"cells":{},"pad":""#.to_owned();
        big.push_str(
            &"a".repeat(tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES + 1 - big.len()),
        );
        big.push_str(r#""}"#);
        let big_path = tmp.path().join("big.json");
        std::fs::write(&big_path, big).unwrap();
        assert!(read_cached_probe_snapshot(big_path).await.is_none());

        let fifo = tmp.path().join("fifo.json");
        crate::test_fs_helpers::make_fifo(&fifo);
        let fifo_path = fifo.clone();
        let snapshot = crate::test_fs_helpers::run_async_no_fifo_block(
            &fifo_path,
            false,
            "probe cache snapshot FIFO",
            read_cached_probe_snapshot(fifo_path.clone()),
        )
        .await;
        assert!(snapshot.is_none());
    }
}
