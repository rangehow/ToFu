use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;
use tofu_core_utils::network_auth::route_health::{
    AdmissionError, ProbeMethod, RouteFailure, RouteHealth, RouteObservation,
};
use tofu_core_utils::network_auth::route_specs::{
    NetworkRoutePolicy, ProxyEnvironment, RequestRoute,
};
use url::Url;

struct Settings(PathBuf);

impl Settings {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let directory =
            std::env::temp_dir().join(format!("tofu-route-health-{}-{id}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(
            directory.join("server_config.json"),
            json!({
                "proxy_pool": [{"id":"global","scope":"global","url":"http://proxy.test:3128",
                    "enabled":true,"credential_vault":"proxy_global_auth"}]
            })
            .to_string(),
        )
        .unwrap();
        Self(directory)
    }

    fn load(&self, generation: u64) -> NetworkRoutePolicy {
        NetworkRoutePolicy::load(&self.0, ProxyEnvironment::default(), [], generation).unwrap()
    }
}

impl Drop for Settings {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn latency(ms: f64) -> RouteObservation {
    RouteObservation::Reachable {
        latency_ms: Some(ms),
        quality: 0,
    }
}

fn network_fail() -> RouteObservation {
    RouteObservation::Failed(RouteFailure::Network)
}

#[test]
fn cold_fanout_coalesces_and_only_recovered_lines_are_admitted() {
    let settings = Settings::new();
    let url =
        Url::parse("https://user:password@example.test:8443/message?q=secret#ignored").unwrap();
    let routes = settings
        .load(1)
        .specs(&url, None, RequestRoute::Managed, |_| {
            Some("user:secret".into())
        })
        .unwrap();
    let now = Instant::now();
    let mut health = RouteHealth::new(1, |delay| delay);
    let cold = health.admit(&url, &routes, 1, now, false).unwrap();
    assert!(cold.routes.is_empty());
    assert!(cold.probes_pending);
    assert_eq!(cold.probes.len(), 2);
    for probe in &cold.probes {
        assert_eq!(probe.url.as_str(), "https://example.test:8443/");
        assert_eq!(probe.method, ProbeMethod::Head);
    }
    let coalesced = health.admit(&url, &routes, 1, now, false).unwrap();
    assert!(coalesced.probes_pending);
    assert!(coalesced.probes.is_empty());

    for probe in cold.probes {
        let result = if probe.route.proxy_url().is_none() {
            network_fail()
        } else {
            // Even an HTTP error from the origin proves route reachability.
            probe.response(404, Some(100.0))
        };
        assert!(health.report_probe(probe.ticket, result, now));
    }
    let available = health.admit(&url, &routes, 1, now, false).unwrap();
    assert_eq!(available.routes.len(), 1);
    assert_eq!(available.routes[0].route.id, "pool:global:g1");
    assert!(!available.probes_pending);
    assert!(available.retry_at.is_none());
    let later = now + Duration::from_secs(5);
    let mut recovering = health.admit(&url, &routes, 1, later, false).unwrap();
    assert_eq!(recovering.routes[0].route.id, "pool:global:g1");
    assert_eq!(recovering.probes.len(), 1);
    let direct = recovering.probes.pop().unwrap();
    assert_eq!(direct.route.id, "direct");
    assert!(health.report_probe(direct.ticket, latency(10.0), later));

    let ready = health.admit(&url, &routes, 1, later, false).unwrap();
    assert_eq!(
        ready
            .routes
            .iter()
            .map(|route| route.route.id.as_str())
            .collect::<Vec<_>>(),
        ["direct", "pool:global:g1"]
    );
    let direct = ready.routes.into_iter().next().unwrap();
    assert!(health.report_request(
        direct.ticket,
        RouteObservation::Failed(RouteFailure::Midstream),
        later,
    ));
    let revalidating = health.admit(&url, &routes, 1, later, false).unwrap();
    assert_eq!(revalidating.routes[0].route.id, "pool:global:g1");
    assert_eq!(revalidating.probes[0].route.id, "direct");
    let another_port = Url::parse("https://example.test:8444/").unwrap();
    assert!(health
        .admit(&another_port, &routes, 1, later, false)
        .unwrap()
        .routes
        .is_empty());
}

#[test]
fn dead_routes_fail_closed_with_distinct_recovery_budgets() {
    let settings = Settings::new();
    let url = Url::parse("https://chatgpt.com/backend-api/socket?unused=key").unwrap();
    let routes = settings
        .load(8)
        .specs(&url, None, RequestRoute::Managed, |_| {
            Some("user:secret".into())
        })
        .unwrap();
    let mut health = RouteHealth::new(8, |delay| delay);
    let now = Instant::now();
    let cold = health.admit(&url, &routes, 8, now, false).unwrap();
    for probe in cold.probes {
        assert_eq!(probe.url.as_str(), "https://chatgpt.com/backend-api/socket");
        assert_eq!(probe.method, ProbeMethod::SubscriptionPost);
        let result = if probe.route.proxy_url().is_none() {
            network_fail()
        } else {
            assert_eq!(
                probe.response(403, None),
                RouteObservation::Failed(RouteFailure::PolicyBlocked)
            );
            probe.response(407, None)
        };
        assert!(health.report_probe(probe.ticket, result, now));
    }
    let dead = health.admit(&url, &routes, 8, now, false).unwrap();
    assert!(dead.routes.is_empty());
    assert!(!dead.probes_pending);
    let first_recovery = now + Duration::from_secs(5);
    assert_eq!(dead.retry_at, Some(first_recovery));
    let mut retry = health
        .admit(&url, &routes, 8, first_recovery, false)
        .unwrap();
    let probe = retry.probes.pop().unwrap();
    assert_eq!(probe.route.id, "direct");
    assert!(health.report_probe(probe.ticket, network_fail(), first_recovery));
    let dead = health
        .admit(&url, &routes, 8, first_recovery, false)
        .unwrap();
    assert!(dead.routes.is_empty());
    assert_eq!(dead.retry_at, Some(now + Duration::from_secs(20)));
}

#[test]
fn stale_probe_never_overwrites_a_newer_request_or_configuration() {
    let settings = Settings::new();
    let url = Url::parse("https://one.test").unwrap();
    let routes = settings
        .load(4)
        .specs(&url, None, RequestRoute::Managed, |_| {
            Some("user:secret".into())
        })
        .unwrap();
    let mut health = RouteHealth::new(4, |delay| delay);
    let now = Instant::now();
    for probe in health.admit(&url, &routes, 4, now, false).unwrap().probes {
        assert!(health.report_probe(probe.ticket, latency(100.0), now));
    }
    health.advance_generation(4);
    let mut refresh = health.admit(&url, &routes, 4, now, true).unwrap();
    let request = refresh.routes.remove(0);
    let probe = refresh.probes.remove(0);
    assert_eq!(probe.route.id, request.route.id);
    assert!(health.report_request(request.ticket, latency(50.0), now));
    assert!(!health.report_probe(probe.ticket, network_fail(), now));
    assert_eq!(
        health
            .admit(&url, &routes, 4, now, false)
            .unwrap()
            .routes
            .len(),
        2
    );
    let newer = health.admit(&url, &routes, 4, now, false).unwrap();
    health.advance_generation(5);
    assert_eq!(
        health.admit(&url, &routes, 4, now, false).err(),
        Some(AdmissionError::StaleTopology)
    );
    assert!(!health.report_probe(refresh.probes.remove(0).ticket, latency(5.0), now));
    assert!(!health.report_request(
        newer.routes.into_iter().next().unwrap().ticket,
        latency(5.0),
        now
    ));
}

#[test]
fn rotating_proxy_credentials_invalidates_old_results_and_allows_cancelled_probes_to_restart() {
    let settings = Settings::new();
    let policy = settings.load(2);
    let url = Url::parse("https://example.test").unwrap();
    let old = policy
        .specs(&url, None, RequestRoute::Managed, |_| {
            Some("user:old".into())
        })
        .unwrap();
    let new = policy
        .specs(&url, None, RequestRoute::Managed, |_| {
            Some("user:new".into())
        })
        .unwrap();
    let mut health = RouteHealth::new(2, |delay| delay);
    let now = Instant::now();
    let mut cold = health.admit(&url, &old, 2, now, false).unwrap();
    let old_proxy = cold.probes.pop().unwrap();
    let mut current = health.admit(&url, &new, 2, now, false).unwrap();
    let proxy = current.probes.pop().unwrap();
    assert_eq!(old_proxy.route.id, proxy.route.id);
    assert!(!health.report_probe(old_proxy.ticket, latency(1.0), now));
    assert!(health
        .admit(&url, &new, 2, now, false)
        .unwrap()
        .routes
        .is_empty());
    health.cancel_probe(proxy.ticket);
    assert_eq!(
        health
            .admit(&url, &new, 2, now, false)
            .unwrap()
            .probes
            .len(),
        1
    );
}

#[test]
fn explicit_routes_and_local_bypasses_do_not_require_speculative_probes() {
    let settings = Settings::new();
    let policy = settings.load(0);
    let url = Url::parse("http://localhost:8080").unwrap();
    let mut health = RouteHealth::new(0, |delay| delay);
    for request in [
        RequestRoute::Managed,
        RequestRoute::Proxy("http://explicit.test:9030"),
    ] {
        let routes = policy
            .specs(&url, None, request, |_| {
                panic!("local/explicit cannot fetch pool secrets")
            })
            .unwrap();
        let admission = health
            .admit(&url, &routes, 0, Instant::now(), false)
            .unwrap();
        assert_eq!(admission.routes.len(), 1);
        assert!(admission.probes.is_empty());
    }
}
