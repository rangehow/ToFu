use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tofu_core_utils::network_auth::route_health::ProbeMethod;
use tofu_core_utils::network_auth::route_service::{
    OutboundRouteService, ProbeRequest, ProxyVault, RouteProbe, RouteServiceError,
    RouteUnavailableReason,
};
use tofu_core_utils::network_auth::route_specs::{ProxyEnvironment, RoutePolicyError};

const OWNER: u64 = 7;
const URL: &str = "https://destination.test/issue?query=private";

struct Settings(PathBuf);

impl Settings {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "tofu-route-service-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn save(&self, settings: &Value) {
        let name = self.0.join("server_config.json");
        let temp = name.with_extension("tmp");
        std::fs::write(&temp, settings.to_string()).unwrap();
        std::fs::rename(temp, name).unwrap();
    }
}

impl Drop for Settings {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct FixtureVault;
impl ProxyVault for FixtureVault {
    fn resolve(&self, name: &str) -> Option<String> {
        (name == "proxy_fixture_auth").then(|| "fixture:mock-token".into())
    }
}

fn fixture_config(endpoint: SocketAddr) -> Value {
    json!({"proxy_pool": [{
        "id": "fixture", "scope": "global", "enabled": true,
        "url": format!("http://{endpoint}"), "credential_vault": "proxy_fixture_auth",
    }]})
}

fn service(config: &Settings, probe: Arc<dyn RouteProbe>) -> Arc<OutboundRouteService> {
    OutboundRouteService::new(
        OWNER,
        config.0.clone(),
        ProxyEnvironment::default(),
        Vec::new(),
        Arc::new(FixtureVault),
        probe,
        [42; 32],
        |time| time,
    )
}

struct LoopbackProbe;

impl RouteProbe for LoopbackProbe {
    fn probe(&self, request: ProbeRequest) -> Option<u16> {
        // The direct candidate is unavailable in this fixture. No request can
        // leave loopback, even when destination supervision fails.
        let proxy = request.proxy_url?;
        let address: SocketAddr = format!("{}:{}", proxy.host_str()?, proxy.port()?)
            .parse()
            .ok()?;
        assert!(address.ip().is_loopback());
        assert_eq!(proxy.username(), "fixture");
        assert_eq!(proxy.password(), Some("mock-token"));
        assert_eq!(request.method, ProbeMethod::Head);
        assert_eq!(request.url.as_str(), "https://destination.test/");
        let mut stream = TcpStream::connect_timeout(&address, request.connect_timeout).ok()?;
        stream.set_read_timeout(Some(request.read_timeout)).ok()?;
        write!(stream, "HEAD / HTTP/1.1\r\nHost: destination.test\r\n\r\n").ok()?;
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).ok()?;
        line.split_ascii_whitespace().nth(1)?.parse().ok()
    }
}

fn report(url: &str, route: &Value, ok: bool) -> Value {
    json!({"url": url, "route_id": route["route_id"], "route": route, "ok": ok, "latency_ms": 8})
}

#[test]
fn callback_roundtrip_uses_healthy_loopback_proxy_and_signed_one_use_reports() {
    let config = Settings::new();
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = proxy.local_addr().unwrap();
    config.save(&fixture_config(address));
    let mock = std::thread::spawn(move || {
        for (method, status) in [("HEAD /", 404), ("GET /issue", 200)] {
            let (stream, _) = proxy.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).unwrap();
            assert!(line.starts_with(method), "{line}");
            write!(
                stream.get_mut(),
                "HTTP/1.1 {status} fixture\r\nContent-Length: 0\r\n\r\n"
            )
            .unwrap();
        }
    });
    let service = service(&config, Arc::new(LoopbackProbe));
    let request = json!({"url": URL, "scope": null});
    assert_eq!(
        service.dispatch(8, "network.route_candidates", &request),
        Err(RouteServiceError::Forbidden)
    );
    let response = service
        .dispatch(OWNER, "network.route_candidates", &request)
        .unwrap();
    let routes = response.as_array().unwrap();
    assert_eq!(routes.len(), 1);
    let route = &routes[0];
    assert_eq!(route["route_id"], "pool:fixture:g1");
    let via = url::Url::parse(route["proxy_url"].as_str().unwrap()).unwrap();
    assert_eq!(via.port(), Some(address.port()));
    assert_eq!(via.host_str(), Some("127.0.0.1"));

    let mut request_stream = TcpStream::connect(address).unwrap();
    request_stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    write!(
        request_stream,
        "GET /issue HTTP/1.1\r\nHost: destination.test\r\n\r\n"
    )
    .unwrap();
    let mut status = String::new();
    BufReader::new(request_stream)
        .read_line(&mut status)
        .unwrap();
    assert!(status.starts_with("HTTP/1.1 200"));
    mock.join().unwrap();

    let evidence = report(URL, route, true);
    let mut forged = evidence.clone();
    forged["route"]["report_token"] = json!("invalid.signature");
    assert_eq!(
        service.dispatch(OWNER, "network.report", &forged),
        Err(RouteServiceError::InvalidReport)
    );
    assert_eq!(
        service.dispatch(
            OWNER,
            "network.report",
            &report("https://another-origin.test", route, true)
        ),
        Err(RouteServiceError::InvalidReport)
    );
    let mut rerouted = evidence.clone();
    rerouted["route"]["proxy_url"] = json!("http://127.0.0.1:9/");
    assert_eq!(
        service.dispatch(OWNER, "network.report", &rerouted),
        Err(RouteServiceError::InvalidReport)
    );
    assert_eq!(
        service
            .dispatch(OWNER, "network.report", &evidence)
            .unwrap(),
        json!({"accepted": true})
    );
    assert_eq!(
        service
            .dispatch(OWNER, "network.report", &evidence)
            .unwrap(),
        json!({"accepted": false})
    );

    let again = service
        .dispatch(OWNER, "network.route_candidates", &request)
        .unwrap();
    assert_eq!(again[0]["route_id"], route["route_id"]);
    let failure = report(URL, &again[0], false);
    assert_eq!(
        service.dispatch(OWNER, "network.report", &failure).unwrap(),
        json!({"accepted": true})
    );
    assert_eq!(
        service.dispatch(OWNER, "network.route_candidates", &request),
        Err(RouteServiceError::RouteUnavailable(
            RouteUnavailableReason::AllUnhealthy
        ))
    );
}

struct AlwaysDead;
impl RouteProbe for AlwaysDead {
    fn probe(&self, _request: ProbeRequest) -> Option<u16> {
        None
    }
}

#[test]
fn warmed_direct_route_cannot_escape_a_failed_subscription_proxy() {
    struct DirectOnly;
    impl RouteProbe for DirectOnly {
        fn probe(&self, request: ProbeRequest) -> Option<u16> {
            request.proxy_url.is_none().then_some(200)
        }
    }
    let config = Settings::new();
    config.save(&json!({"proxy_pool":[{"id":"models","scope":"subscription",
        "enabled":true,"url":"http://proxy.test:3128"}]}));
    let svc = service(&config, Arc::new(DirectOnly));
    let global = json!({"url":URL,"scope":"global"});
    let model = json!({"url":URL,"scope":"subscription"});
    let direct = svc
        .dispatch(OWNER, "network.route_candidates", &global)
        .unwrap();
    assert_eq!(direct[0]["mode"], "direct");
    assert_eq!(
        svc.dispatch(OWNER, "network.report", &report(URL, &direct[0], true))
            .unwrap(),
        json!({"accepted":true})
    );
    assert_eq!(
        svc.dispatch(OWNER, "network.route_candidates", &model),
        Err(RouteServiceError::RouteUnavailable(
            RouteUnavailableReason::AllUnhealthy
        ))
    );
    config.save(&json!({"proxy_bypass_domains":["destination.test"]}));
    assert_eq!(
        svc.dispatch(OWNER, "network.route_candidates", &model)
            .unwrap()[0]["mode"],
        "direct"
    );
}

#[test]
fn settings_failure_override_and_changed_topology_fail_closed() {
    let config = Settings::new();
    let service = service(&config, Arc::new(AlwaysDead));
    let request = json!({"url": URL, "scope": "global"});
    assert_eq!(
        service.dispatch(OWNER, "network.route_candidates", &request),
        Err(RouteServiceError::Policy(
            RoutePolicyError::SettingsUnavailable
        ))
    );
    config.save(&json!({}));
    let direct = service
        .dispatch(OWNER, "network.route_candidates", &request)
        .unwrap();
    assert_eq!(direct[0]["mode"], "direct");
    assert_eq!(
        service.dispatch(
            OWNER,
            "network.route_candidates",
            &json!({"url": URL, "proxy": "direct"})
        ),
        Err(RouteServiceError::InvalidRequest)
    );
    config.save(&fixture_config("127.0.0.1:9".parse().unwrap()));
    let stale = report(URL, &direct[0], true);
    assert_eq!(
        service.dispatch(OWNER, "network.report", &stale).unwrap(),
        json!({"accepted": false})
    );
    assert_eq!(
        service.dispatch(OWNER, "network.route_candidates", &request),
        Err(RouteServiceError::RouteUnavailable(
            RouteUnavailableReason::AllUnhealthy
        ))
    );
    config.save(&json!({"proxy_pool": "bad"}));
    assert_eq!(
        service.dispatch(OWNER, "network.route_candidates", &request),
        Err(RouteServiceError::Policy(RoutePolicyError::InvalidSettings))
    );
}

#[derive(Default)]
struct ShutdownGate {
    lifecycle: Mutex<(bool, bool)>,
    changed: Condvar,
}

impl RouteProbe for ShutdownGate {
    fn probe(&self, request: ProbeRequest) -> Option<u16> {
        let mut lifecycle = self.lifecycle.lock().unwrap();
        lifecycle.0 = true;
        self.changed.notify_all();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !request.cancelled() && std::time::Instant::now() < deadline {
            lifecycle = self
                .changed
                .wait_timeout(lifecycle, Duration::from_millis(5))
                .unwrap()
                .0;
        }
        assert!(request.cancelled());
        lifecycle.1 = true;
        self.changed.notify_all();
        None
    }
}

#[test]
fn shutdown_wakes_cold_waiters_and_signals_probes() {
    let config = Settings::new();
    config.save(&fixture_config("127.0.0.1:9".parse().unwrap()));
    let gate = Arc::new(ShutdownGate::default());
    let service = service(&config, gate.clone());
    let waiter = service.clone();
    let task = std::thread::spawn(move || {
        waiter.dispatch(OWNER, "network.route_candidates", &json!({"url": URL}))
    });
    let start = gate.lifecycle.lock().unwrap();
    let (started, _) = gate
        .changed
        .wait_timeout_while(start, Duration::from_secs(2), |lifecycle| !lifecycle.0)
        .unwrap();
    assert!(started.0);
    drop(started);
    service.close();
    assert_eq!(task.join().unwrap(), Err(RouteServiceError::Unavailable));
    let lifecycle = gate.lifecycle.lock().unwrap();
    let (lifecycle, _) = gate
        .changed
        .wait_timeout_while(lifecycle, Duration::from_secs(2), |lifecycle| !lifecycle.1)
        .unwrap();
    assert!(lifecycle.1);
    assert_eq!(
        RouteServiceError::Unavailable.binding_error()["kind"],
        "error"
    );
    assert_eq!(
        service.dispatch(OWNER, "network.route_candidates", &json!({"url": URL})),
        Err(RouteServiceError::Unavailable)
    );
}

#[test]
fn empty_candidates_distinguish_unconfigured_from_all_unhealthy() {
    let unconfigured = Settings::new();
    let unconfigured_service = service(&unconfigured, Arc::new(AlwaysDead));
    let request = json!({"url": URL, "scope": "subscription"});
    let missing = unconfigured_service
        .dispatch(OWNER, "network.route_candidates", &request)
        .unwrap_err();
    assert_eq!(
        missing,
        RouteServiceError::Policy(RoutePolicyError::SettingsUnavailable)
    );

    let configured = Settings::new();
    configured.save(&json!({"proxy_pool":[{"id":"models","scope":"subscription",
        "enabled":true,"url":"http://proxy.test:3128"}]}));
    let configured_service = service(&configured, Arc::new(AlwaysDead));
    let unhealthy = configured_service
        .dispatch(OWNER, "network.route_candidates", &request)
        .unwrap_err();
    assert_eq!(
        unhealthy,
        RouteServiceError::RouteUnavailable(RouteUnavailableReason::AllUnhealthy)
    );
    assert_ne!(missing, unhealthy);
    assert!(RouteUnavailableReason::AllUnhealthy.retryable());
    assert_ne!(
        RouteUnavailableReason::NotConfigured.as_str(),
        RouteUnavailableReason::AllUnhealthy.as_str()
    );
    assert_eq!(
        RouteServiceError::RouteUnavailable(RouteUnavailableReason::NotConfigured).binding_error()
            ["message"],
        "No outbound network route is configured"
    );
}
