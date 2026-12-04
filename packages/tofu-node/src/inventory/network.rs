//! Controlled network reachability reporting (`NetworkFacts` in `node_manifest_v1.schema.json`).
//!
//! Probes ONLY explicitly configured targets in the node's own local config
//! (`resource_fabric.probe_targets`). Never scans arbitrary LAN/internet hosts,
//! never auto-enables network export, and classifies HTTP 401 as `auth_required`
//! and 403 as `policy_denied` rather than `unavailable`.

use crate::http::{self, HttpError};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_OBSERVATION_TTL_S: f64 = 300.0;

fn classify_http(status: u16) -> &'static str {
    match status {
        200..=399 => "reachable",
        401 => "auth_required",
        403 | 451 => "policy_denied",
        408 | 429 | 500..=599 => "degraded",
        400..=499 => "reachable",
        _ => "unknown",
    }
}

/// Probe explicitly registered target endpoints from node-local config.
pub fn collect_observations(agent_id: &str, now: f64, revision: u64) -> Vec<Value> {
    let cfg = crate::config::load();
    let Some(targets) = cfg
        .get("resource_fabric")
        .and_then(|rf| rf.get("probe_targets"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut observations = std::collections::HashMap::new();
    for entry in targets {
        let Some(target) = entry.get("target").and_then(Value::as_str) else {
            continue;
        };
        let Some(url) = entry.get("url").and_then(Value::as_str) else {
            continue;
        };
        let protocol = entry
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or("https");
        if target.is_empty() || url.is_empty() {
            continue;
        }
        let (state, http_status, latency_ms, detail) =
            *observations.entry(url).or_insert_with(|| {
                let started = Instant::now();
                match http::probe_status(url, PROBE_TIMEOUT) {
                    Ok(status) => (
                        classify_http(status),
                        Some(status),
                        Some((started.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0),
                        None,
                    ),
                    Err(HttpError::Timeout) => ("unavailable", None, None, Some("probe timeout")),
                    Err(HttpError::Unreachable(_)) => (
                        "unavailable",
                        None,
                        None,
                        Some("probe connection unavailable"),
                    ),
                }
            });
        let mut obs = serde_json::Map::new();
        obs.insert("source_node_id".into(), json!(agent_id));
        obs.insert("target".into(), json!(target));
        obs.insert("access_kind".into(), json!("native"));
        obs.insert("protocol".into(), json!(protocol));
        obs.insert("state".into(), json!(state));
        obs.insert("evidence_source".into(), json!("probe"));
        obs.insert("observed_at".into(), json!(now));
        obs.insert("ttl_seconds".into(), json!(DEFAULT_OBSERVATION_TTL_S));
        obs.insert("revision".into(), json!(revision));
        if let Some(code) = http_status {
            obs.insert("http_status".into(), json!(code));
        }
        if let Some(ms) = latency_ms {
            obs.insert("latency_ms".into(), json!(ms));
        }
        if let Some(d) = detail {
            obs.insert("detail".into(), json!(d));
        }
        out.push(Value::Object(obs));
    }
    out
}

/// Declared exported services from node-local config (never auto-authorized).
pub fn exported_services() -> Vec<Value> {
    let cfg = crate::config::load();
    let Some(items) = cfg
        .get("resource_fabric")
        .and_then(|rf| rf.get("exported_services"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(service_id) = item.get("service_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(target) = item.get("target").and_then(Value::as_str) else {
            continue;
        };
        let protocol = item
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or("https");
        let bridge_kind = item
            .get("bridge_kind")
            .and_then(Value::as_str)
            .unwrap_or("service_relay");
        out.push(json!({
            "service_id": service_id,
            "target": target,
            "protocol": protocol,
            "bridge_kind": bridge_kind,
            "authorization": "required",
        }));
    }
    out
}

pub fn network_facts(agent_id: &str, route: &str, now: f64, revision: u64) -> Value {
    let reachability = collect_observations(agent_id, now, revision);
    let exported = exported_services();
    json!({
        "connection_kind": route,
        "reachability": reachability,
        "exported_services": exported,
        "gateway_refs": [],
    })
}
