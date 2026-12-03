//! Remote provider catalog sync, local engine auto-discovery, and local
//! endpoint health-target projection / resync planning.
//!
//! Pure-Rust authority for:
//!   - `lib/llm_dispatch/provider_catalog_sync.py`
//!   - `lib/llm_dispatch/autodiscover_local.py`
//!   - `lib/llm_dispatch/health_local.py`

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::url::{
    is_local_endpoint, is_raw_ip_host, normalize_base_url, parse_host_port, port_key, Cidr,
};

pub const WELL_KNOWN_ENGINES: &[(&str, &str, &str, u16)] = &[
    ("ollama", "Ollama", "127.0.0.1", 11434),
    ("vllm", "vLLM", "127.0.0.1", 8000),
    ("sglang", "SGLang", "127.0.0.1", 30000),
    ("llamacpp", "llama.cpp", "127.0.0.1", 8080),
];

pub fn stable_csync_id(kind: &str, parts: &[String]) -> String {
    let joined = parts.join("\0");
    let mut hasher = Sha256::new();
    hasher.update(joined.as_bytes());
    let digest = &hex::encode(hasher.finalize())[..24];
    format!("csync-{kind}-{digest}")
}

pub fn sanitize_capabilities(raw: &Value) -> Vec<String> {
    let Some(arr) = raw.as_array() else {
        return vec!["text".to_owned()];
    };
    let mut caps = BTreeSet::new();
    for item in arr.iter().take(64) {
        if let Some(s) = item.as_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty()
                && trimmed.chars().count() <= 256
                && !trimmed.chars().any(|c| (c as u32) < 32)
            {
                caps.insert(trimmed.to_owned());
            }
        }
    }
    caps.into_iter().collect()
}

pub fn normalized_catalog_sync_state(value: &Value) -> Value {
    let normalize_ledger = |raw: Option<&Value>| -> Map<String, Value> {
        let mut out = Map::new();
        let Some(obj) = raw.and_then(Value::as_object) else {
            return out;
        };
        for (access, mids_val) in obj {
            let Some(mids) = mids_val.as_array() else {
                continue;
            };
            let set: BTreeSet<String> = mids
                .iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            out.insert(
                access.clone(),
                Value::Array(set.into_iter().map(Value::String).collect()),
            );
        }
        out
    };
    let obj = value.as_object();
    json!({
        "added": normalize_ledger(obj.and_then(|o| o.get("added"))),
        "dismissed": normalize_ledger(obj.and_then(|o| o.get("dismissed"))),
    })
}

pub fn eligible_catalog_targets(document: &Value, cidrs: &[Cidr]) -> Vec<Value> {
    let mut accesses: BTreeMap<&str, &Value> = BTreeMap::new();
    if let Some(arr) = document.get("provider_accesses").and_then(Value::as_array) {
        for row in arr {
            if let Some(aid) = row.get("provider_access_id").and_then(Value::as_str) {
                accesses.insert(aid, row);
            }
        }
    }
    let mut creds_by_access: BTreeMap<&str, Vec<&Value>> = BTreeMap::new();
    if let Some(arr) = document.get("credentials").and_then(Value::as_array) {
        for row in arr {
            if !row.is_object() {
                continue;
            }
            if row.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            if row.get("kind").and_then(Value::as_str).unwrap_or("") != "api_key" {
                continue;
            }
            let secret_ref = row
                .get("secret_reference")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if secret_ref.is_empty() {
                continue;
            }
            if let Some(aid) = row.get("provider_access_id").and_then(Value::as_str) {
                creds_by_access.entry(aid).or_default().push(row);
            }
        }
    }

    let mut targets = Vec::new();
    if let Some(conns) = document.get("connections").and_then(Value::as_array) {
        for row in conns {
            if !row.is_object() || row.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            let Some(access_id) = row.get("provider_access_id").and_then(Value::as_str) else {
                continue;
            };
            let Some(access) = accesses.get(access_id) else {
                continue;
            };
            let protocol = row
                .get("protocol")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("openai");
            if !matches!(protocol, "openai" | "openai_responses" | "anthropic") {
                continue;
            }
            let base_url = row
                .get("base_url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .trim_end_matches('/');
            if base_url.is_empty() || is_local_endpoint(base_url, cidrs) {
                continue;
            }
            let conn_id = row
                .get("connection_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let mut matched_cred: Option<&Value> = None;
            if let Some(cands) = creds_by_access.get(access_id) {
                for cand in cands {
                    let authorized = cand
                        .get("authorization")
                        .and_then(|a| a.get("connection_ids"))
                        .and_then(Value::as_array);
                    if let Some(auth_ids) = authorized {
                        if !auth_ids.is_empty()
                            && !auth_ids.iter().any(|v| v.as_str() == Some(conn_id))
                        {
                            continue;
                        }
                    }
                    matched_cred = Some(cand);
                    break;
                }
            }
            let Some(cred) = matched_cred else {
                continue;
            };
            let provider_id = access.get("provider_id").cloned().unwrap_or(Value::Null);
            let display_name = access
                .get("display_name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    access
                        .get("provider_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or(access_id);
            let extra_headers = row
                .get("extra_headers")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            targets.push(json!({
                "access_id": access_id,
                "provider_id": provider_id,
                "display_name": display_name,
                "connection_id": conn_id,
                "base_url": base_url,
                "protocol": protocol,
                "extra_headers": extra_headers,
                "secret_reference": cred.get("secret_reference").and_then(Value::as_str).unwrap_or(""),
            }));
        }
    }
    targets
}

pub fn known_model_ids(document: &Value, access_id: &str) -> BTreeSet<String> {
    let mut known = BTreeSet::new();
    let conn_ids: HashSet<&str> = document
        .get("connections")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|r| r.get("provider_access_id").and_then(Value::as_str) == Some(access_id))
                .filter_map(|r| r.get("connection_id").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    let mut offering_ids: HashSet<&str> = HashSet::new();
    if let Some(offerings) = document.get("offerings").and_then(Value::as_array) {
        for row in offerings {
            if row.get("provider_access_id").and_then(Value::as_str) != Some(access_id) {
                continue;
            }
            if let Some(oid) = row.get("offering_id").and_then(Value::as_str) {
                offering_ids.insert(oid);
            }
            let pending = row
                .get("pending_model_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if !pending.is_empty() {
                known.insert(pending.to_owned());
            }
            if let Some(confirmed) = row
                .get("model")
                .and_then(|m| m.get("model_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                known.insert(confirmed.to_owned());
            }
        }
    }
    if let Some(deployments) = document.get("deployments").and_then(Value::as_array) {
        for row in deployments {
            let cid_match = row
                .get("connection_id")
                .and_then(Value::as_str)
                .is_some_and(|c| conn_ids.contains(c));
            let oid_match = row
                .get("offering_id")
                .and_then(Value::as_str)
                .is_some_and(|o| offering_ids.contains(o));
            if cid_match || oid_match {
                if let Some(wire) = row
                    .get("wire_model_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    known.insert(wire.to_owned());
                }
            }
        }
    }
    known
}

/// Reconcile deleted synced models against the live routing document.
/// Returns `{state, changed, dismissed_events: [{access_id, gone}]}`.
pub fn reconcile_deleted_synced_models(document: &Value, state: &Value) -> Value {
    let mut norm = normalized_catalog_sync_state(state);
    let mut state_changed = false;
    let mut events = Vec::new();
    let access_keys: Vec<String> = norm["added"]
        .as_object()
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default();

    for access_id in access_keys {
        let mids: Vec<String> = norm["added"][&access_id]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let known = known_model_ids(document, &access_id);
        let gone: Vec<String> = mids
            .iter()
            .filter(|m| !known.contains(*m))
            .cloned()
            .collect();
        if gone.is_empty() {
            continue;
        }
        let remaining: Vec<Value> = mids
            .into_iter()
            .filter(|m| known.contains(m))
            .map(Value::String)
            .collect();
        if remaining.is_empty() {
            norm["added"].as_object_mut().unwrap().remove(&access_id);
        } else {
            norm["added"]
                .as_object_mut()
                .unwrap()
                .insert(access_id.clone(), Value::Array(remaining));
        }
        let dism_map = norm["dismissed"].as_object_mut().unwrap();
        let entry = dism_map
            .entry(access_id.clone())
            .or_insert_with(|| Value::Array(Vec::new()));
        let arr = entry.as_array_mut().unwrap();
        for mid in &gone {
            if !arr.iter().any(|v| v.as_str() == Some(mid.as_str())) {
                arr.push(Value::String(mid.clone()));
            }
        }
        let mut sorted_gone = gone;
        sorted_gone.sort();
        events.push(json!({"access_id": access_id, "gone": sorted_gone}));
        state_changed = true;
    }
    json!({
        "state": norm,
        "changed": state_changed,
        "events": events,
    })
}

/// Remove `csync-offering-` pending rows whose `pending_model_id` is in `ineligible_ids`.
pub fn apply_withdraw_ineligible_synced(
    working: &Value,
    access_id: &str,
    ineligible_ids: &BTreeSet<String>,
) -> Value {
    if ineligible_ids.is_empty() {
        return json!({"changed": false, "withdrawn": [], "working": working});
    }
    let offerings = working
        .get("offerings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut doomed = HashSet::new();
    let mut withdrawn = BTreeSet::new();
    for row in &offerings {
        let oid = row.get("offering_id").and_then(Value::as_str).unwrap_or("");
        let pid = row
            .get("pending_model_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        if row.get("provider_access_id").and_then(Value::as_str) == Some(access_id)
            && row.get("identity_state").and_then(Value::as_str) == Some("pending_identity")
            && ineligible_ids.contains(pid)
            && oid.starts_with("csync-offering-")
        {
            doomed.insert(oid.to_owned());
            withdrawn.insert(pid.to_owned());
        }
    }
    if doomed.is_empty() {
        return json!({"changed": false, "withdrawn": [], "working": working});
    }
    let mut out = working.clone();
    if let Some(obj) = out.as_object_mut() {
        let kept_offerings: Vec<Value> = offerings
            .into_iter()
            .filter(|r| {
                let oid = r.get("offering_id").and_then(Value::as_str).unwrap_or("");
                !doomed.contains(oid)
            })
            .collect();
        let kept_deployments: Vec<Value> = obj
            .get("deployments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|r| {
                let oid = r.get("offering_id").and_then(Value::as_str).unwrap_or("");
                !doomed.contains(oid)
            })
            .collect();
        obj.insert("offerings".into(), Value::Array(kept_offerings));
        obj.insert("deployments".into(), Value::Array(kept_deployments));
    }
    json!({
        "changed": true,
        "withdrawn": withdrawn.into_iter().collect::<Vec<_>>(),
        "working": out,
    })
}

// ── Local Auto-Discovery ──

pub fn local_candidates(ollama_host: &str) -> Vec<Value> {
    let mut rows: Vec<(&str, &str, String, u16)> = WELL_KNOWN_ENGINES
        .iter()
        .map(|&(eng, name, host, port)| (eng, name, host.to_owned(), port))
        .collect();
    let trimmed = ollama_host.trim();
    if !trimmed.is_empty() {
        let (host, port) = parse_host_port(trimmed, 11434);
        if !host.is_empty() {
            let h = if matches!(
                host.to_ascii_lowercase().as_str(),
                "0.0.0.0" | "::" | "localhost" | "::1"
            ) {
                "127.0.0.1".to_owned()
            } else {
                host
            };
            rows.push(("ollama", "Ollama", h, port));
        }
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (eng, name, host, port) in rows {
        let key = port_key(&host, port);
        if seen.insert(key) {
            out.push(json!({
                "engine": eng,
                "name": name,
                "host": host,
                "port": port,
            }));
        }
    }
    out
}

pub fn covered_port_keys(urls: &[String]) -> Vec<String> {
    let mut keys = BTreeSet::new();
    for raw in urls {
        let norm = normalize_base_url(raw.trim());
        let default_port = if norm.to_ascii_lowercase().starts_with("https://") {
            443
        } else {
            80
        };
        let (host, port) = parse_host_port(&norm, default_port);
        if !host.is_empty() {
            keys.insert(port_key(&host, port));
        }
    }
    keys.into_iter().collect()
}

pub fn normalized_autodiscover_state(value: &Value) -> Value {
    let Some(obj) = value.as_object() else {
        return json!({"added": {}, "dismissed": []});
    };
    let mut added = Map::new();
    if let Some(a) = obj.get("added").and_then(Value::as_object) {
        for (k, v) in a {
            if let Some(pid) = v.as_str() {
                added.insert(k.clone(), Value::String(pid.to_owned()));
            }
        }
    }
    let dismissed: Vec<Value> = obj
        .get("dismissed")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| Value::String(s.to_owned()))
                .collect()
        })
        .unwrap_or_default();
    json!({"added": added, "dismissed": dismissed})
}

pub fn reconcile_deleted_auto_providers(
    provider_ids: &BTreeSet<String>,
    covered: &BTreeSet<String>,
    state: &Value,
) -> Value {
    let mut norm = normalized_autodiscover_state(state);
    let gone: Vec<String> = norm["added"]
        .as_object()
        .map(|o| {
            o.iter()
                .filter(|(_, pid)| pid.as_str().is_none_or(|p| !provider_ids.contains(p)))
                .map(|(k, _)| k.clone())
                .collect()
        })
        .unwrap_or_default();
    if gone.is_empty() {
        return json!({"state": norm, "changed": false, "gone": []});
    }
    let added = norm["added"].as_object_mut().unwrap();
    for key in &gone {
        added.remove(key);
    }
    let dismissed = norm["dismissed"].as_array_mut().unwrap();
    for key in &gone {
        if !covered.contains(key) && !dismissed.iter().any(|v| v.as_str() == Some(key.as_str())) {
            dismissed.push(Value::String(key.clone()));
        }
    }
    let mut sorted_gone = gone;
    sorted_gone.sort();
    json!({"state": norm, "changed": true, "gone": sorted_gone})
}

// ── Local Health Target Projection ──

pub fn local_health_targets(document: &Value, cidrs: &[Cidr]) -> Vec<Value> {
    let mut providers: BTreeMap<&str, &Value> = BTreeMap::new();
    if let Some(arr) = document.get("providers").and_then(Value::as_array) {
        for row in arr {
            if let Some(pid) = row.get("provider_id").and_then(Value::as_str) {
                providers.insert(pid, row);
            }
        }
    }
    let mut accesses: BTreeMap<&str, &Value> = BTreeMap::new();
    if let Some(arr) = document.get("provider_accesses").and_then(Value::as_array) {
        for row in arr {
            if row.get("enabled").and_then(Value::as_bool) == Some(true) {
                if let Some(aid) = row.get("provider_access_id").and_then(Value::as_str) {
                    accesses.insert(aid, row);
                }
            }
        }
    }
    let mut credential_free_conns: HashSet<&str> = HashSet::new();
    if let Some(arr) = document.get("credentials").and_then(Value::as_array) {
        for row in arr {
            if row.get("enabled").and_then(Value::as_bool) == Some(true)
                && row.get("kind").and_then(Value::as_str) == Some("local_identity")
            {
                if let Some(cids) = row
                    .get("authorization")
                    .and_then(|a| a.get("connection_ids"))
                    .and_then(Value::as_array)
                {
                    for cid in cids.iter().filter_map(Value::as_str) {
                        credential_free_conns.insert(cid);
                    }
                }
            }
        }
    }
    let mut conns_by_access: BTreeMap<&str, Vec<&Value>> = BTreeMap::new();
    if let Some(arr) = document.get("connections").and_then(Value::as_array) {
        for row in arr {
            let aid = row.get("provider_access_id").and_then(Value::as_str);
            let cid = row.get("connection_id").and_then(Value::as_str);
            if row.get("enabled").and_then(Value::as_bool) == Some(true)
                && aid.is_some_and(|a| accesses.contains_key(a))
                && cid.is_some_and(|c| credential_free_conns.contains(c))
            {
                conns_by_access.entry(aid.unwrap()).or_default().push(row);
            }
        }
    }
    let mut offerings: BTreeMap<&str, &Value> = BTreeMap::new();
    if let Some(arr) = document.get("offerings").and_then(Value::as_array) {
        for row in arr {
            if row.get("enabled").and_then(Value::as_bool) == Some(true)
                && row.get("stale").and_then(Value::as_bool) != Some(true)
            {
                if let Some(oid) = row.get("offering_id").and_then(Value::as_str) {
                    offerings.insert(oid, row);
                }
            }
        }
    }
    let mut models_by_access: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    if let Some(arr) = document.get("deployments").and_then(Value::as_array) {
        for dep in arr {
            let Some(oid) = dep.get("offering_id").and_then(Value::as_str) else {
                continue;
            };
            let Some(offering) = offerings.get(oid) else {
                continue;
            };
            let model_id = if offering.get("identity_state").and_then(Value::as_str)
                == Some("pending_identity")
            {
                offering.get("pending_model_id").and_then(Value::as_str)
            } else {
                offering
                    .get("model")
                    .and_then(|m| m.get("model_id"))
                    .and_then(Value::as_str)
            };
            if let (Some(mid), Some(aid)) = (
                model_id.filter(|s| !s.is_empty()),
                offering.get("provider_access_id").and_then(Value::as_str),
            ) {
                models_by_access
                    .entry(aid)
                    .or_default()
                    .insert(mid.to_owned());
            }
        }
    }

    let mut targets = Vec::new();
    for (access_id, rows) in conns_by_access {
        let access = accesses[access_id];
        let Some(pid) = access.get("provider_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(provider) = providers.get(pid) else {
            continue;
        };
        let endpoints: Vec<String> = rows
            .iter()
            .filter_map(|r| r.get("base_url").and_then(Value::as_str))
            .filter(|u| is_local_endpoint(u, cidrs) || is_raw_ip_host(u))
            .map(normalize_base_url)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if endpoints.is_empty() {
            continue;
        }
        if provider.get("brand").and_then(Value::as_str) != Some("local")
            && !endpoints.iter().all(|ep| is_local_endpoint(ep, cidrs))
        {
            continue;
        }
        let display_name = access
            .get("display_name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| provider.get("name").and_then(Value::as_str))
            .unwrap_or("");
        let configured_ids: Vec<String> = models_by_access
            .get(access_id)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();
        targets.push(json!({
            "provider_id": pid,
            "display_name": display_name,
            "endpoints": endpoints,
            "configured_model_ids": configured_ids,
        }));
    }
    targets.sort_by(|a, b| {
        a["provider_id"]
            .as_str()
            .unwrap_or("")
            .cmp(b["provider_id"].as_str().unwrap_or(""))
    });
    targets
}

// ── Catalog Sync Planners (`provider_catalog_sync.py`) ──

pub fn build_synced_entries(
    access_id: &str,
    connection_id: &str,
    known_ids: &BTreeSet<String>,
    priority_base: i64,
    rows: &[Value],
) -> Value {
    let mut known = known_ids.clone();
    let mut offerings = Vec::new();
    let mut deployments = Vec::new();
    let mut added_ids = Vec::new();

    for (offset, row) in rows.iter().enumerate() {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let model_id = obj
            .get("model_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if model_id.is_empty() || known.contains(model_id) {
            continue;
        }
        let offering_id = stable_csync_id("offering", &[access_id.to_owned(), model_id.to_owned()]);
        let deployment_id = stable_csync_id(
            "deployment",
            &[
                access_id.to_owned(),
                connection_id.to_owned(),
                model_id.to_owned(),
            ],
        );
        let priority = priority_base + offset as i64;
        offerings.push(json!({
            "offering_id": offering_id,
            "provider_access_id": access_id,
            "identity_state": "pending_identity",
            "pending_model_id": model_id,
            "enabled": true,
            "stale": false,
            "capabilities": sanitize_capabilities(obj.get("capabilities").unwrap_or(&Value::Null)),
            "inherited_model_fields": obj.get("inherited_model_fields").cloned().unwrap_or_else(|| json!({})),
            "inference_profile": obj.get("inference_profile").cloned().unwrap_or_else(|| json!({})),
            "context_window": obj.get("context_window").cloned().unwrap_or(Value::Null),
            "priority": priority,
        }));
        deployments.push(json!({
            "deployment_id": deployment_id,
            "offering_id": offering_id,
            "connection_id": connection_id,
            "wire_model_id": model_id,
            "identity_confidence": "pending",
            "probe_status": "unprobed",
            "priority": priority,
        }));
        known.insert(model_id.to_owned());
        added_ids.push(model_id.to_owned());
    }

    json!({
        "offerings": offerings,
        "deployments": deployments,
        "appended": !offerings.is_empty(),
        "added_ids": added_ids,
    })
}

pub fn plan_display_name_adoptions(
    access_id: &str,
    listed_models: &[Value],
    working: &Value,
) -> Value {
    let mut declared: BTreeMap<String, String> = BTreeMap::new();
    for row in listed_models {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let mid = obj.get("model_id").and_then(Value::as_str).unwrap_or("");
        let dname = obj
            .get("display_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if !mid.is_empty() && !dname.is_empty() {
            declared.insert(mid.to_owned(), dname.to_owned());
        }
    }
    if declared.is_empty() {
        return json!({"candidates": []});
    }

    let models = working
        .get("models")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut by_identity: BTreeMap<(String, String), (usize, &Value)> = BTreeMap::new();
    for (idx, row) in models.iter().enumerate() {
        let cid = row.get("creator_id").and_then(Value::as_str).unwrap_or("");
        let mid = row.get("model_id").and_then(Value::as_str).unwrap_or("");
        by_identity.insert((cid.to_owned(), mid.to_owned()), (idx, row));
    }

    let mut candidates = Vec::new();
    if let Some(offerings) = working.get("offerings").and_then(Value::as_array) {
        for off in offerings {
            if off.get("provider_access_id").and_then(Value::as_str) != Some(access_id) {
                continue;
            }
            let Some(mref) = off.get("model").and_then(Value::as_object) else {
                continue;
            };
            let cid = mref.get("creator_id").and_then(Value::as_str).unwrap_or("");
            let mid = mref.get("model_id").and_then(Value::as_str).unwrap_or("");
            let Some(&(idx, model_row)) = by_identity.get(&(cid.to_owned(), mid.to_owned())) else {
                continue;
            };
            if let Some(decl_name) = declared.get(mid) {
                candidates.push(json!({
                    "model_index": idx,
                    "creator_id": cid,
                    "model_id": mid,
                    "current_display_name": model_row.get("display_name").cloned().unwrap_or(Value::Null),
                    "declared_name": decl_name,
                }));
            }
        }
    }
    json!({"candidates": candidates})
}

pub fn partition_listed_models(
    raw_models: &[Value],
    eligible_ids: &BTreeSet<String>,
    max_catalog_models: usize,
) -> Value {
    let mut listed_ids: BTreeSet<String> = BTreeSet::new();
    for row in raw_models {
        if let Some(mid) = row
            .as_object()
            .and_then(|o| o.get("model_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            listed_ids.insert(mid.to_owned());
        }
    }
    let ineligible: Vec<String> = listed_ids
        .iter()
        .filter(|id| !eligible_ids.contains(*id))
        .cloned()
        .collect();
    let eligible_sorted: Vec<String> = eligible_ids.iter().cloned().collect();
    json!({
        "is_empty": raw_models.is_empty(),
        "is_aggregator": raw_models.len() > max_catalog_models,
        "listed_count": raw_models.len(),
        "eligible_ids": eligible_sorted,
        "ineligible_ids": ineligible,
    })
}

pub fn select_new_models(
    models: &[Value],
    known_ids: &BTreeSet<String>,
    dismissed_ids: &BTreeSet<String>,
    max_additions: Option<usize>,
) -> Value {
    let mut selected: Vec<Value> = Vec::new();
    for row in models {
        let Some(mid) = row
            .as_object()
            .and_then(|o| o.get("model_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if known_ids.contains(mid) || dismissed_ids.contains(mid) {
            continue;
        }
        selected.push(row.clone());
    }
    let total_new = selected.len();
    let truncated = max_additions.is_some_and(|cap| total_new > cap);
    if let Some(cap) = max_additions {
        if selected.len() > cap {
            selected.truncate(cap);
        }
    }
    let added_ids: BTreeSet<String> = selected
        .iter()
        .filter_map(|r| {
            r.get("model_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
        .collect();
    json!({
        "selected": selected,
        "added_ids": added_ids.into_iter().collect::<Vec<_>>(),
        "total_new": total_new,
        "truncated": truncated,
    })
}

pub fn apply_state_update(
    state: &Value,
    access_id: &str,
    withdrawn_ids: &[String],
    added_ids: &[String],
    clear_dismissed_on_add: bool,
) -> Value {
    let mut norm = normalized_catalog_sync_state(state);
    let mut changed = false;

    if !withdrawn_ids.is_empty() {
        let drop_set: HashSet<&str> = withdrawn_ids.iter().map(String::as_str).collect();
        if let Some(added_map) = norm.get_mut("added").and_then(Value::as_object_mut) {
            if let Some(arr) = added_map.get_mut(access_id).and_then(Value::as_array_mut) {
                let before = arr.len();
                arr.retain(|v| !v.as_str().is_some_and(|s| drop_set.contains(s)));
                if arr.len() != before {
                    changed = true;
                }
                if arr.is_empty() {
                    added_map.remove(access_id);
                }
            }
        }
    }

    if !added_ids.is_empty() {
        let add_set: BTreeSet<String> = added_ids.iter().cloned().collect();
        if let Some(added_map) = norm.get_mut("added").and_then(Value::as_object_mut) {
            let entry = added_map
                .entry(access_id.to_owned())
                .or_insert_with(|| Value::Array(Vec::new()));
            let arr = entry.as_array_mut().unwrap();
            let mut merged: BTreeSet<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect();
            let before = merged.len();
            merged.extend(add_set.iter().cloned());
            if merged.len() != before {
                changed = true;
            }
            *arr = merged.into_iter().map(Value::String).collect();
        }
        if clear_dismissed_on_add {
            if let Some(dism_map) = norm.get_mut("dismissed").and_then(Value::as_object_mut) {
                if let Some(arr) = dism_map.get_mut(access_id).and_then(Value::as_array_mut) {
                    let before = arr.len();
                    arr.retain(|v| !v.as_str().is_some_and(|s| add_set.contains(s)));
                    if arr.len() != before {
                        changed = true;
                    }
                }
            }
        }
    }

    json!({
        "state": norm,
        "changed": changed,
    })
}

pub fn plan_import_targets(document: &Value, provider_id: &str, cidrs: &[Cidr]) -> Value {
    let access_ids: HashSet<String> = document
        .get("provider_accesses")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|r| r.get("provider_id").and_then(Value::as_str) == Some(provider_id))
                .filter_map(|r| r.get("provider_access_id").and_then(Value::as_str))
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if access_ids.is_empty() {
        return json!({
            "error_kind": "provider_not_found",
            "error_field": "provider_id",
            "error_message": "provider not found",
            "targets": [],
        });
    }
    let targets: Vec<Value> = eligible_catalog_targets(document, cidrs)
        .into_iter()
        .filter(|t| {
            t.get("access_id")
                .and_then(Value::as_str)
                .is_some_and(|a| access_ids.contains(a))
        })
        .collect();
    if targets.is_empty() {
        return json!({
            "error_kind": "provider_listing_unavailable",
            "error_field": Value::Null,
            "error_message": "this provider has no enabled remote connection with a saved API key to list models from",
            "targets": [],
        });
    }
    json!({
        "error_kind": Value::Null,
        "error_field": Value::Null,
        "error_message": Value::Null,
        "targets": targets,
    })
}

pub fn catalog_poll_step(
    disabled: bool,
    runtime_enabled: bool,
    clock_now: f64,
    next_sync_at: Option<f64>,
    force_sync: bool,
    boot_delay: f64,
    sync_interval: f64,
) -> Value {
    if disabled {
        return json!({
            "action": "inactive",
            "reason": "disabled",
            "next_sync_at": next_sync_at,
            "force_sync": force_sync,
            "next_poll_s": Value::Null,
        });
    }
    if !runtime_enabled {
        return json!({
            "action": "inactive",
            "reason": "stopped",
            "next_sync_at": next_sync_at,
            "force_sync": force_sync,
            "next_poll_s": Value::Null,
        });
    }
    let eff_next = next_sync_at.unwrap_or(clock_now + boot_delay);
    if clock_now < eff_next && !force_sync {
        return json!({
            "action": "defer",
            "reason": Value::Null,
            "next_sync_at": eff_next,
            "force_sync": false,
            "next_poll_s": eff_next - clock_now,
        });
    }
    json!({
        "action": "sweep",
        "reason": Value::Null,
        "next_sync_at": clock_now + sync_interval,
        "force_sync": false,
        "next_poll_s": sync_interval,
    })
}

// ── Local Auto-Discovery Planners (`autodiscover_local.py`) ──

pub fn autodiscover_plan_poll(
    disabled: bool,
    runtime_enabled: bool,
    clock_now: f64,
    next_sweep_at: Option<f64>,
    force_full_probe: bool,
    boot_delay: f64,
    sweep_interval: f64,
) -> Value {
    if disabled {
        return json!({
            "action": "inactive",
            "reason": "disabled",
            "next_sweep_at": next_sweep_at,
            "force_full": force_full_probe,
            "next_force_full": force_full_probe,
            "next_poll_s": Value::Null,
        });
    }
    if !runtime_enabled {
        return json!({
            "action": "inactive",
            "reason": "stopped",
            "next_sweep_at": next_sweep_at,
            "force_full": force_full_probe,
            "next_force_full": force_full_probe,
            "next_poll_s": Value::Null,
        });
    }
    let eff_next = next_sweep_at.unwrap_or(clock_now + boot_delay);
    if clock_now < eff_next && !force_full_probe {
        return json!({
            "action": "defer",
            "reason": Value::Null,
            "next_sweep_at": eff_next,
            "force_full": false,
            "next_force_full": false,
            "next_poll_s": eff_next - clock_now,
        });
    }
    json!({
        "action": "sweep",
        "reason": Value::Null,
        "next_sweep_at": clock_now + sweep_interval,
        "force_full": force_full_probe,
        "next_force_full": false,
        "next_poll_s": sweep_interval,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn autodiscover_record_poll_result(
    authority_loaded: bool,
    generation_matches: bool,
    clock_now: f64,
    next_sweep_at: Option<f64>,
    open_keys: &BTreeSet<String>,
    probed_keys: &BTreeSet<String>,
    added_keys: &BTreeSet<String>,
    empty_keys: &BTreeSet<String>,
    previous_empty: &BTreeSet<String>,
    probe_due_at: &BTreeMap<String, f64>,
    next_probe_delay: &BTreeMap<String, f64>,
    sweep_interval: f64,
    max_probe_interval: f64,
) -> Value {
    let remaining = (next_sweep_at.unwrap_or(clock_now) - clock_now).max(0.0);
    if !generation_matches || !authority_loaded {
        return json!({
            "updated": false,
            "next_poll_s": remaining,
        });
    }
    let mut due_map = probe_due_at.clone();
    let mut delay_map = next_probe_delay.clone();

    let closed_keys: Vec<String> = due_map
        .keys()
        .filter(|k| !open_keys.contains(*k))
        .cloned()
        .collect();
    for k in closed_keys {
        due_map.remove(&k);
        delay_map.remove(&k);
    }

    for k in probed_keys {
        if added_keys.contains(k) {
            due_map.remove(k);
            delay_map.remove(k);
            continue;
        }
        let delay = sweep_interval.max(delay_map.get(k).copied().unwrap_or(sweep_interval));
        due_map.insert(k.clone(), clock_now + delay);
        delay_map.insert(
            k.clone(),
            max_probe_interval.min(sweep_interval.max(delay * 2.0)),
        );
    }

    let mut current_empty: BTreeSet<String> = previous_empty
        .intersection(open_keys)
        .filter(|k| !probed_keys.contains(*k))
        .cloned()
        .collect();
    current_empty.extend(empty_keys.iter().cloned());
    let newly_empty: Vec<String> = current_empty.difference(previous_empty).cloned().collect();
    let log_msg = if newly_empty.is_empty() {
        Value::Null
    } else {
        json!(format!(
            "[AutoDiscover] {} answers but serves no models; full HTTP probes back off to <={:.0}s while TCP topology checks remain {:.0}s",
            newly_empty.join(", "),
            max_probe_interval,
            sweep_interval
        ))
    };

    json!({
        "updated": true,
        "probe_due_at": due_map,
        "next_probe_delay": delay_map,
        "empty_keys": current_empty.into_iter().collect::<Vec<_>>(),
        "last_open_keys": open_keys.iter().cloned().collect::<Vec<_>>(),
        "newly_empty": newly_empty,
        "log_message": log_msg,
        "next_poll_s": remaining,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn autodiscover_plan_candidates(
    ollama_host: &str,
    covered: &BTreeSet<String>,
    dismissed: &BTreeSet<String>,
    force_full: bool,
    previous_open: &BTreeSet<String>,
    probe_due_at: &BTreeMap<String, f64>,
    clock_now: f64,
) -> Vec<Value> {
    local_candidates(ollama_host)
        .into_iter()
        .map(|cand| {
            let engine = cand["engine"].as_str().unwrap_or("");
            let name = cand["name"].as_str().unwrap_or("");
            let host = cand["host"].as_str().unwrap_or("");
            let port = cand["port"].as_u64().unwrap_or(0) as u16;
            let key = port_key(host, port);
            let skip = covered.contains(&key) || dismissed.contains(&key);
            let probe_due = force_full
                || !previous_open.contains(&key)
                || clock_now >= probe_due_at.get(&key).copied().unwrap_or(0.0);
            json!({
                "engine": engine,
                "name": name,
                "host": host,
                "port": port,
                "key": key,
                "skip": skip,
                "probe_due": probe_due,
                "base_url": format!("http://{host}:{port}/v1"),
                "provider_id": format!("auto_{engine}_{port}"),
                "display_name": format!("{name} (auto)"),
            })
        })
        .collect()
}

// ── Local Health Check Planners (`health_local.py`) ──

pub fn health_local_ephemeral_endpoints(slots: &[Value], cidrs: &[Cidr]) -> Vec<Value> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<Value> = Vec::new();
    for slot in slots {
        let Some(obj) = slot.as_object() else {
            continue;
        };
        let pid = obj.get("provider_id").and_then(Value::as_str).unwrap_or("");
        if !pid.starts_with("ephemeral:") {
            continue;
        }
        let base_url = obj
            .get("base_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim_end_matches('/');
        if base_url.is_empty() {
            continue;
        }
        if !is_local_endpoint(base_url, cidrs) && !is_raw_ip_host(base_url) {
            continue;
        }
        if seen.insert(base_url.to_owned()) {
            let api_key = obj.get("api_key").and_then(Value::as_str).unwrap_or("");
            out.push(json!({
                "endpoint": base_url,
                "api_key": api_key,
            }));
        }
    }
    out
}

pub fn health_local_parse_models_response(
    status_ok: bool,
    status_code: i64,
    body_json: Option<&Value>,
    json_error: Option<&str>,
    effective_url: &str,
) -> Value {
    if !status_ok {
        return json!({
            "ok": false,
            "status": format!("http-{status_code}"),
        });
    }
    if let Some(err) = json_error.filter(|s| !s.is_empty()) {
        return json!({
            "ok": false,
            "status": format!("bad-json: {err}"),
        });
    }
    let mut served = BTreeSet::new();
    if let Some(arr) = body_json
        .and_then(|d| d.get("data"))
        .and_then(Value::as_array)
    {
        for item in arr {
            if let Some(mid) = item
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                served.insert(mid.to_owned());
            }
        }
    }
    json!({
        "ok": true,
        "status": "ok",
        "served_models": served.into_iter().collect::<Vec<_>>(),
        "effective_url": effective_url,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn health_local_evaluate_check(
    provider_id: &str,
    endpoint: &str,
    endpoints_count: usize,
    configured_model_ids: &BTreeSet<String>,
    check_ok: bool,
    check_status: &str,
    effective_url: &str,
    served_models: &BTreeSet<String>,
    previous_streak: i64,
    resync_every: i64,
) -> Value {
    if !check_ok {
        return json!({
            "ok": false,
            "next_streak": 0,
            "action": "cooldown",
            "reason": check_status,
            "should_resync": false,
            "effective_url": endpoint,
        });
    }
    let next_streak = previous_streak + 1;
    let eff = if effective_url.is_empty() {
        endpoint
    } else {
        effective_url
    };
    let managed = provider_id.starts_with("auto_") || provider_id.starts_with("managed_");
    let periodic = next_streak % resync_every.max(1) == 0;
    let should_resync = managed
        && endpoints_count == 1
        && (served_models != configured_model_ids || eff != endpoint || periodic);
    let added: Vec<String> = served_models
        .difference(configured_model_ids)
        .cloned()
        .collect();
    let removed: Vec<String> = configured_model_ids
        .difference(served_models)
        .cloned()
        .collect();

    json!({
        "ok": true,
        "next_streak": next_streak,
        "action": "clear_cooldown",
        "effective_url": eff,
        "should_resync": should_resync,
        "added": added,
        "removed": removed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_csync_id_is_deterministic() {
        let id = stable_csync_id("offering", &["acc1".into(), "m1".into()]);
        assert!(id.starts_with("csync-offering-"));
        assert_eq!(id.len(), "csync-offering-".len() + 24);
    }

    #[test]
    fn local_candidates_dedupes_ollama_host() {
        let c1 = local_candidates("http://localhost:11434");
        assert_eq!(c1.len(), 4);
        let c2 = local_candidates("http://127.0.0.1:22434");
        assert_eq!(c2.len(), 5);
    }
}
