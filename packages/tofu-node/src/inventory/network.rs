//! Controlled network reachability reporting (`NetworkFacts` in `node_manifest_v1.schema.json`).
//!
//! Probes ONLY explicitly configured targets in the node's own local config
//! (`resource_fabric.probe_targets`). Never scans arbitrary LAN/internet hosts,
//! never auto-enables network export, and classifies HTTP 401 as `auth_required`
//! and 403 as `policy_denied` rather than `unavailable`.

use crate::http::{self, HttpError};
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tofu_resource_fabric::{
    network::{
        http_service::HttpService,
        public_page::PublicWebShare,
        tcp_service::{self, TcpService},
    },
    ServiceId,
};

pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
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
pub fn collect_observations(
    cfg: &crate::config::Config,
    agent_id: &str,
    now: f64,
    revision: u64,
) -> Vec<Value> {
    let shares = public_web_exports(cfg);
    let services = http_services(cfg);
    let shared_targets: std::collections::HashSet<_> = shares
        .iter()
        .map(PublicWebShare::target)
        .chain(services.iter().map(HttpService::target))
        .collect();
    let targets = cfg
        .get("resource_fabric")
        .and_then(|rf| rf.get("probe_targets"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let target = entry["target"].as_str()?;
            let url = entry["url"].as_str()?;
            let protocol = entry["protocol"].as_str().unwrap_or("https");
            (!target.is_empty() && !url.is_empty() && !shared_targets.contains(target))
                .then_some((target, url, protocol, None))
        })
        .chain(shares.iter().map(|share| {
            let page = share.page();
            (share.target(), page.target(), page.protocol(), Some(page))
        }))
        .chain(services.iter().map(|service| {
            (
                service.target(),
                service.endpoint(),
                service.protocol(),
                None,
            )
        }));
    let mut out = Vec::new();
    let mut observations = std::collections::HashMap::new();
    for (target, url, protocol, public_page) in targets {
        let (state, http_status, latency_ms, detail) = *observations
            .entry((url, public_page.is_some()))
            .or_insert_with(|| {
                let started = Instant::now();
                let status = match public_page {
                    Some(page) => http::request_public_page(page, "HEAD", PROBE_TIMEOUT)
                        .map(|response| response.status()),
                    None => http::probe_status(url, PROBE_TIMEOUT),
                };
                match status {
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
    #[cfg(unix)]
    for service in tcp_services(cfg) {
        let started = Instant::now();
        let (host, port) = service.connect_address();
        let result = crate::commands::egress::wire::dial(host, port, PROBE_TIMEOUT);
        let mut observation = json!({
            "source_node_id": agent_id, "target": service.target(), "access_kind": "native",
            "protocol": tcp_service::PROTOCOL, "state": if result.is_ok() { "reachable" } else { "unavailable" },
            "evidence_source": "probe", "observed_at": now, "ttl_seconds": DEFAULT_OBSERVATION_TTL_S,
            "revision": revision,
        });
        if result.is_ok() {
            observation["latency_ms"] = json!(started.elapsed().as_secs_f64() * 1000.0);
        }
        out.push(observation);
    }
    out
}

/// Canonical page and site exports use the same scoped keys as the Home.
pub(crate) fn public_web_exports(cfg: &crate::config::Config) -> Vec<PublicWebShare> {
    let mut targets = std::collections::BTreeSet::new();
    exported_service_items(cfg)
        .filter_map(|item| {
            ServiceId::parse(item["service_id"].as_str()?).ok()?;
            let share = PublicWebShare::from_target(item["target"].as_str()?)?;
            (item["bridge_kind"].as_str().unwrap_or("service_relay") == "service_relay"
                && item["protocol"].as_str().unwrap_or("https") == share.page().protocol())
            .then_some(share)
        })
        .filter(|share| targets.insert(share.target().to_owned()))
        .collect()
}

pub(crate) fn http_services(cfg: &crate::config::Config) -> Vec<HttpService> {
    let mut targets = std::collections::BTreeSet::new();
    exported_service_items(cfg)
        .filter_map(|item| {
            let service = HttpService::from_target(item["target"].as_str()?)?;
            (item["service_id"] == service.id().as_str()
                && item["bridge_kind"].as_str().unwrap_or("service_relay") == "service_relay"
                && item["protocol"] == service.protocol())
            .then_some(service)
        })
        .filter(|service| targets.insert(service.target().to_owned()))
        .collect()
}

#[cfg(unix)]
pub(crate) fn tcp_services(cfg: &crate::config::Config) -> Vec<TcpService> {
    let mut targets = std::collections::BTreeSet::new();
    exported_service_items(cfg)
        .filter_map(|item| {
            let service = TcpService::from_target(item["target"].as_str()?)?;
            (item["service_id"] == service.id().as_str()
                && item["bridge_kind"].as_str().unwrap_or("service_relay") == "service_relay"
                && item["protocol"] == tcp_service::PROTOCOL)
                .then_some(service)
        })
        .filter(|service| targets.insert(service.target().to_owned()))
        .collect()
}

fn exported_service_items(cfg: &crate::config::Config) -> impl Iterator<Item = &Value> {
    cfg.get("resource_fabric")
        .and_then(|rf| rf.get("exported_services"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

/// Declared exported services from node-local config (never auto-authorized).
pub fn exported_services(cfg: &crate::config::Config) -> Vec<Value> {
    let mut out = Vec::new();
    for item in exported_service_items(cfg) {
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
