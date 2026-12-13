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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    #[test]
    fn classify_http_maps_every_status_bucket() {
        for status in [200, 204, 302, 399, 400, 404, 422] {
            assert_eq!(classify_http(status), "reachable", "status={status}");
        }
        assert_eq!(classify_http(401), "auth_required");
        assert_eq!(classify_http(403), "policy_denied");
        assert_eq!(classify_http(451), "policy_denied");
        for status in [408, 429, 500, 503, 599] {
            assert_eq!(classify_http(status), "degraded", "status={status}");
        }
        for status in [100, 199, 600] {
            assert_eq!(classify_http(status), "unknown", "status={status}");
        }
    }

    #[test]
    fn exported_services_and_typed_projections_validate_and_deduplicate() {
        let cfg: crate::config::Config = serde_json::from_value(json!({
            "resource_fabric": {
                "exported_services": [
                    {
                        "service_id": "api",
                        "target": "http-service:api:http://127.0.0.1:8080/",
                        "protocol": "http"
                    },
                    {
                        "service_id": "api",
                        "target": "http-service:api:http://127.0.0.1:8080/",
                        "protocol": "http"
                    },
                    {
                        "service_id": "wrong-id",
                        "target": "http-service:api:http://127.0.0.1:8080/",
                        "protocol": "http"
                    },
                    {
                        "service_id": "api2",
                        "target": "http-service:api2:http://127.0.0.1:8081/",
                        "protocol": "https"
                    },
                    {
                        "service_id": "pg",
                        "target": "tcp-service:pg:tcp://127.0.0.1:5432",
                        "protocol": "tcp"
                    },
                    {
                        "service_id": "pg",
                        "target": "tcp-service:pg:tcp://127.0.0.1:5432",
                        "protocol": "tcp"
                    },
                    {
                        "service_id": "pg-bad-proto",
                        "target": "tcp-service:pg-bad-proto:tcp://127.0.0.1:5433",
                        "protocol": "http"
                    },
                    {
                        "service_id": "docs",
                        "target": "https://example.com/docs",
                        "protocol": "https"
                    },
                    {
                        "service_id": "docs",
                        "target": "https://example.com/docs",
                        "protocol": "https"
                    },
                    {
                        "service_id": "docs-bad-bridge",
                        "target": "https://example.com/other",
                        "protocol": "https",
                        "bridge_kind": "direct"
                    },
                    {
                        "service_id": "missing-target"
                    },
                    {
                        "target": "https://example.com/no-id"
                    }
                ]
            }
        }))
        .unwrap();

        let exported = exported_services(&cfg);
        assert_eq!(exported.len(), 10);
        for item in &exported {
            assert_eq!(item["authorization"], "required");
        }
        assert_eq!(exported[0]["bridge_kind"], "service_relay");

        let http = http_services(&cfg);
        assert_eq!(http.len(), 1);
        assert_eq!(http[0].id().as_str(), "api");
        assert_eq!(http[0].endpoint(), "http://127.0.0.1:8080/");

        #[cfg(unix)]
        {
            let tcp = tcp_services(&cfg);
            assert_eq!(tcp.len(), 1);
            assert_eq!(tcp[0].id().as_str(), "pg");
            assert_eq!(tcp[0].connect_address(), ("127.0.0.1", 5432));
        }

        let shares = public_web_exports(&cfg);
        assert_eq!(shares.len(), 1);
        assert_eq!(shares[0].target(), "https://example.com/docs");
    }

    #[test]
    fn collect_observations_probes_loopback_http_and_tcp_targets_and_deduplicates() {
        let http_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let http_port = http_listener.local_addr().unwrap().port();
        let ok_hits = Arc::new(AtomicUsize::new(0));
        let ok_hits_server = ok_hits.clone();

        // Expect exactly 4 distinct HTTP probe requests: /ok (deduped), /auth, /deny, /degraded.
        let http_server = std::thread::spawn(move || {
            for _ in 0..4 {
                let (mut stream, _) = http_listener.accept().unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                }
                let path = first.split_whitespace().nth(1).unwrap_or("/");
                let status = match path {
                    "/ok" => {
                        ok_hits_server.fetch_add(1, Ordering::SeqCst);
                        "200 OK"
                    }
                    "/auth" => "401 Unauthorized",
                    "/deny" => "403 Forbidden",
                    "/degraded" => "503 Service Unavailable",
                    other => panic!("unexpected probe path: {other}"),
                };
                let reply =
                    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                stream.write_all(reply.as_bytes()).unwrap();
                stream.flush().unwrap();
            }
        });

        let tcp_live_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let tcp_live_port = tcp_live_listener.local_addr().unwrap().port();
        let tcp_live_server = std::thread::spawn(move || {
            let (_stream, _) = tcp_live_listener.accept().unwrap();
        });
        let closed_port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();

        let ok_url = format!("http://127.0.0.1:{http_port}/ok");
        let auth_url = format!("http://127.0.0.1:{http_port}/auth");
        let deny_url = format!("http://127.0.0.1:{http_port}/deny");
        let degraded_url = format!("http://127.0.0.1:{http_port}/degraded");
        let closed_url = format!("http://127.0.0.1:{closed_port}/down");
        let http_service_target = format!("http-service:svc-ok:{ok_url}");
        let tcp_live_target = format!("tcp-service:live-tcp:tcp://127.0.0.1:{tcp_live_port}");
        let tcp_closed_target = format!("tcp-service:down-tcp:tcp://127.0.0.1:{closed_port}");

        let cfg: crate::config::Config = serde_json::from_value(json!({
            "resource_fabric": {
                "probe_targets": [
                    {"target": "ok-a", "url": ok_url, "protocol": "http"},
                    {"target": "ok-b", "url": ok_url, "protocol": "http"},
                    {"target": http_service_target, "url": closed_url, "protocol": "http"},
                    {"target": "auth-t", "url": auth_url, "protocol": "http"},
                    {"target": "deny-t", "url": deny_url, "protocol": "http"},
                    {"target": "degraded-t", "url": degraded_url, "protocol": "http"},
                    {"target": "down-http", "url": closed_url, "protocol": "http"},
                    {"target": "", "url": ok_url}
                ],
                "exported_services": [
                    {"service_id": "svc-ok", "target": http_service_target, "protocol": "http"},
                    {"service_id": "live-tcp", "target": tcp_live_target, "protocol": "tcp"},
                    {"service_id": "down-tcp", "target": tcp_closed_target, "protocol": "tcp"}
                ]
            }
        }))
        .unwrap();

        let observations = collect_observations(&cfg, "node-probe", 1_700_000_000.0, 7);
        http_server.join().unwrap();
        tcp_live_server.join().unwrap();

        assert_eq!(
            ok_hits.load(Ordering::SeqCst),
            1,
            "/ok must be probed exactly once across probe_targets and exported http_services"
        );

        let by_target: std::collections::HashMap<&str, &Value> = observations
            .iter()
            .map(|obs| (obs["target"].as_str().unwrap(), obs))
            .collect();

        assert_eq!(by_target["ok-a"]["state"], "reachable");
        assert_eq!(by_target["ok-a"]["http_status"], 200);
        assert!(by_target["ok-a"]["latency_ms"].as_f64().unwrap() >= 0.0);
        assert_eq!(by_target["ok-a"]["source_node_id"], "node-probe");
        assert_eq!(by_target["ok-a"]["revision"], 7);
        assert_eq!(by_target["ok-a"]["observed_at"], 1_700_000_000.0);
        assert_eq!(by_target["ok-a"]["ttl_seconds"], DEFAULT_OBSERVATION_TTL_S);

        assert_eq!(by_target["ok-b"]["state"], "reachable");
        assert_eq!(by_target["ok-b"]["http_status"], 200);
        // Colliding probe_target entry was skipped in favor of exported http_services target.
        assert_eq!(
            by_target[http_service_target.as_str()]["state"],
            "reachable"
        );
        assert_eq!(by_target[http_service_target.as_str()]["http_status"], 200);

        assert_eq!(by_target["auth-t"]["state"], "auth_required");
        assert_eq!(by_target["auth-t"]["http_status"], 401);
        assert_eq!(by_target["deny-t"]["state"], "policy_denied");
        assert_eq!(by_target["deny-t"]["http_status"], 403);
        assert_eq!(by_target["degraded-t"]["state"], "degraded");
        assert_eq!(by_target["degraded-t"]["http_status"], 503);

        assert_eq!(by_target["down-http"]["state"], "unavailable");
        assert_eq!(
            by_target["down-http"]["detail"],
            "probe connection unavailable"
        );
        assert!(by_target["down-http"].get("http_status").is_none());
        assert!(by_target["down-http"].get("latency_ms").is_none());

        #[cfg(unix)]
        {
            assert_eq!(by_target[tcp_live_target.as_str()]["state"], "reachable");
            assert_eq!(by_target[tcp_live_target.as_str()]["protocol"], "tcp");
            assert!(
                by_target[tcp_live_target.as_str()]["latency_ms"]
                    .as_f64()
                    .unwrap()
                    >= 0.0
            );
            assert_eq!(
                by_target[tcp_closed_target.as_str()]["state"],
                "unavailable"
            );
            assert!(by_target[tcp_closed_target.as_str()]
                .get("latency_ms")
                .is_none());
        }
    }
}
