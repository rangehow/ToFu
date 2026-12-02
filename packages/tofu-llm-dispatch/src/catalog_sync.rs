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
