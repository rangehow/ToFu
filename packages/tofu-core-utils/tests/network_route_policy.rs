use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Value};
use tofu_core_utils::network_auth::route_specs::{
    NetworkRoutePolicy, ProxyEnvironment, RequestRoute, RoutePolicyError, RouteScope, RouteSpec,
};
use url::Url;

struct Settings(PathBuf);

impl Settings {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let directory =
            std::env::temp_dir().join(format!("tofu-route-policy-{}-{id}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        Self(directory)
    }

    fn save(&self, settings: Value) {
        std::fs::write(self.0.join("server_config.json"), settings.to_string()).unwrap();
    }

    fn load(&self, variables: &[(&str, &str)]) -> Result<NetworkRoutePolicy, RoutePolicyError> {
        NetworkRoutePolicy::load(
            &self.0,
            ProxyEnvironment::from_lookup(|key| {
                variables
                    .iter()
                    .find(|(name, _)| key == *name)
                    .map(|(_, value)| value.to_string())
            }),
            ["registration.test".to_string()],
            4,
        )
    }
}

impl Drop for Settings {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn destination(value: &str) -> Url {
    Url::parse(value).unwrap()
}

fn urls(specs: &[RouteSpec]) -> Vec<Option<&str>> {
    specs
        .iter()
        .map(|route| route.proxy_url().map(Url::as_str))
        .collect()
}

#[test]
fn unavailable_or_malformed_settings_never_become_direct() {
    let dir = Settings::new();
    assert_eq!(
        dir.load(&[]).err(),
        Some(RoutePolicyError::SettingsUnavailable)
    );
    std::fs::write(dir.0.join("server_config.json"), "{unreadable").unwrap();
    assert_eq!(dir.load(&[]).err(), Some(RoutePolicyError::InvalidSettings));
    dir.save(json!({"proxy_pool": false}));
    assert_eq!(dir.load(&[]).err(), Some(RoutePolicyError::InvalidSettings));

    dir.save(json!({}));
    let plan = dir
        .load(&[])
        .unwrap()
        .specs(
            &destination("https://ordinary.test"),
            None,
            RequestRoute::Managed,
            |_| None,
        )
        .unwrap();
    assert_eq!(urls(&plan), [None]);
}

#[test]
fn durable_settings_and_scope_preserve_precedence_and_pool_credential_binding() {
    let dir = Settings::new();
    dir.save(json!({
        "proxy_config": {"https_proxy": "https://saved-override.test:8443"},
        "proxy_pool": [
            {"id":"global","scope":"global","url":"http://global.test:8118","enabled":true},
            {"id":"disabled","scope":"subscription","url":"http://disabled.test:3128","enabled":false},
            {"id":"subscription","scope":"subscription","url":"http://subscriber.test:3128",
             "credential_vault":"proxy_subscription_auth","enabled":true},
            {"id":"duplicate","scope":"global","url":"http://global.test:8118","enabled":true}
        ]
    }));
    let policy = dir
        .load(&[("HTTPS_PROXY", "http://environment.test:9000")])
        .unwrap();
    let ordinary = destination("https://ordinary.test");
    let implicit_global = policy
        .specs(&ordinary, None, RequestRoute::Managed, |_| {
            panic!("global scope cannot read the subscription credential")
        })
        .unwrap();
    assert_eq!(
        urls(&implicit_global),
        [
            None,
            Some("http://global.test:8118/"),
            Some("https://saved-override.test:8443/")
        ]
    );
    let subscription = policy
        .specs(
            &ordinary,
            Some(RouteScope::Subscription),
            RequestRoute::Managed,
            |name| {
                assert_eq!(name, "proxy_subscription_auth");
                Some("user:symbol@:/".into())
            },
        )
        .unwrap();
    assert_eq!(
        subscription
            .iter()
            .map(|route| route.id.as_str())
            .collect::<Vec<_>>(),
        ["pool:subscription:g4", "pool:global:g4", "env:g4"]
    );
    assert_eq!(
        urls(&subscription),
        [
            Some("http://user:symbol%40%3A%2F@subscriber.test:3128/"),
            Some("http://global.test:8118/"),
            Some("https://saved-override.test:8443/")
        ]
    );
    assert_eq!(subscription[0].priority, 0);
    assert_eq!(subscription[0].pool_id.as_deref(), Some("subscription"));

    let known_provider = destination("https://chatgpt.com");
    let automatic = policy
        .specs(&known_provider, None, RequestRoute::Managed, |_| {
            Some("user:token".into())
        })
        .unwrap();
    assert_eq!(automatic[1].pool_id.as_deref(), Some("subscription"));
    let global = policy
        .specs(
            &known_provider,
            Some(RouteScope::Global),
            RequestRoute::Managed,
            |_| panic!("explicit global scope must win over the host default"),
        )
        .unwrap();
    assert_eq!(global[1].pool_id.as_deref(), Some("global"));
}

#[test]
fn explicit_subscription_keeps_proxy_intent_without_losing_direct_exceptions() {
    let dir = Settings::new();
    dir.save(json!({"proxy_bypass_domains":["bypass.test"]}));
    let target = destination("https://opencode.ai/zen/go/v1/chat/completions");
    let routes = |policy: &NetworkRoutePolicy, url: &Url| {
        policy.specs(
            url,
            Some(RouteScope::Subscription),
            RequestRoute::Managed,
            |_| None,
        )
    };
    let plain = dir.load(&[]).unwrap();
    assert_eq!(urls(&routes(&plain, &target).unwrap()), [None]);
    for key in ["https_proxy", "HTTPS_PROXY", "ALL_PROXY"] {
        let policy = dir
            .load(&[
                (key, "http://proxy.test:8080"),
                ("NO_PROXY", "internal.test"),
            ])
            .unwrap();
        assert_eq!(
            urls(&routes(&policy, &target).unwrap()),
            [Some("http://proxy.test:8080/")]
        );
        for url in [
            "http://127.0.0.1:8000",
            "https://internal.test",
            "https://bypass.test",
        ] {
            assert_eq!(urls(&routes(&policy, &destination(url)).unwrap()), [None]);
        }
    }
    dir.save(
        json!({"proxy_pool":[{"id":"locked","scope":"subscription","enabled":true,
        "url":"http://proxy.test:3128","credential_vault":"proxy_locked_auth"}]}),
    );
    assert_eq!(
        routes(&dir.load(&[]).unwrap(), &target).err(),
        Some(RoutePolicyError::CredentialUnavailable)
    );
}

#[test]
fn bypasses_apply_only_to_matching_hosts_and_explicit_proxy_still_pins() {
    let dir = Settings::new();
    dir.save(json!({
        "proxy_config": {"http_proxy": "http://saved.test:3128"},
        "proxy_bypass_domains": ["configured.test", ".configured-suffix.test"]
    }));
    let policy = dir.load(&[
        ("PROXY_BYPASS_DOMAINS", "environment-bypass.test"),
        ("no_proxy", ".environment-suffix.test,port.test:9001,10.0.0.0/8,2001:db8::/32,[2001:db9::1]:8080"),
    ]).unwrap();
    for target in [
        "http://localhost",
        "http://127.9.8.7",
        "http://0.0.0.0",
        "http://[::1]",
        "http://169.254.1.1",
        "http://[fe80::1]",
        "http://registration.test",
        "http://configured.test",
        "http://sub.configured-suffix.test",
        "http://environment-bypass.test",
        "http://sub.environment-suffix.test",
        "http://port.test:9001",
        "http://10.2.3.4",
        "http://[2001:db8::15]",
        "http://[2001:db9::1]:8080",
    ] {
        assert_eq!(
            urls(
                &policy
                    .specs(&destination(target), None, RequestRoute::Managed, |_| None)
                    .unwrap()
            ),
            [None],
            "{target}"
        );
    }
    for target in [
        "http://sub.configured.test",
        "http://falseregistration.test",
        "http://bad-environment-suffix.test",
        "http://port.test:9002",
        "http://[2001:db9::1]:8081",
    ] {
        assert_eq!(
            urls(
                &policy
                    .specs(&destination(target), None, RequestRoute::Managed, |_| None)
                    .unwrap()
            ),
            [None, Some("http://saved.test:3128/")],
            "{target}"
        );
    }
    let pinned = policy
        .specs(
            &destination("https://configured.test"),
            None,
            RequestRoute::Proxy("http://explicit.test:8181"),
            |_| None,
        )
        .unwrap();
    assert_eq!(urls(&pinned), [Some("http://explicit.test:8181/")]);
    let direct = policy
        .specs(
            &destination("http://ordinary.test"),
            None,
            RequestRoute::Direct,
            |_| None,
        )
        .unwrap();
    assert_eq!(urls(&direct), [None]);
}

#[test]
fn environment_scheme_fallback_and_cgi_header_handling() {
    let dir = Settings::new();
    dir.save(json!({}));
    let policy = dir
        .load(&[
            ("http_proxy", "http://lower.test:8081"),
            ("HTTP_PROXY", "http://uppercase.test:8082"),
            ("HTTPS_PROXY", "http://secure.test:8083"),
            ("ALL_PROXY", "socks5h://socks.test:1080"),
        ])
        .unwrap();
    for (url, proxy) in [
        ("ws://ordinary.test/path", "http://lower.test:8081/"),
        ("wss://ordinary.test/path", "http://secure.test:8083/"),
        ("ssh://ordinary.test/path", "http://secure.test:8083/"),
    ] {
        assert_eq!(
            urls(
                &policy
                    .specs(&destination(url), None, RequestRoute::Managed, |_| None)
                    .unwrap()
            ),
            [None, Some(proxy)]
        );
    }
    let cgi = dir
        .load(&[
            ("REQUEST_METHOD", "GET"),
            ("HTTP_PROXY", "http://untrusted-header.test:8888"),
            ("ALL_PROXY", "socks5h://socks.test:1080"),
        ])
        .unwrap();
    assert_eq!(
        urls(
            &cgi.specs(
                &destination("http://ordinary.test"),
                None,
                RequestRoute::Managed,
                |_| None
            )
            .unwrap()
        ),
        [None, Some("socks5h://socks.test:1080")]
    );
}

#[test]
fn unavailable_only_proxy_secret_and_invalid_override_fail_closed() {
    let dir = Settings::new();
    dir.save(json!({"proxy_pool": [
        {"id":"auth","scope":"global","url":"http://proxy.test:3128","credential_vault":"proxy_auth_auth","enabled":true}
    ]}));
    let policy = dir.load(&[]).unwrap();
    let target = destination("https://ordinary.test");
    assert_eq!(
        policy
            .specs(&target, None, RequestRoute::Managed, |_| None)
            .err(),
        Some(RoutePolicyError::CredentialUnavailable)
    );
    assert_eq!(
        policy
            .specs(&target, None, RequestRoute::Proxy("file:///bad"), |_| None)
            .err(),
        Some(RoutePolicyError::InvalidProxy)
    );
    assert_eq!(
        policy
            .specs(
                &destination("file:///bad"),
                None,
                RequestRoute::Managed,
                |_| None
            )
            .err(),
        Some(RoutePolicyError::InvalidDestination)
    );
}
