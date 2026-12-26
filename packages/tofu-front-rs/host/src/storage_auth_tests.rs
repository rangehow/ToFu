use super::*;
use crate::auth::local_admin_context;
use http::header::HeaderValue;
use serde_json::json;

struct FakeValidator {
    token: String,
    result: Result<Option<AuthContext>, AuthError>,
}

impl CredentialValidator for FakeValidator {
    fn validate(&self, token: &str) -> Result<Option<AuthContext>, AuthError> {
        if token == self.token {
            self.result.clone()
        } else {
            Ok(None)
        }
    }
}

fn header(value: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("authorization", HeaderValue::from_str(value).unwrap());
    headers
}

fn context_with(scopes: &[&str]) -> AuthContext {
    AuthContext {
        key_id: "key".to_string(),
        name: "key".to_string(),
        scopes: scopes.iter().map(|scope| (*scope).to_string()).collect(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(7),
        account_user_id: String::new(),
        tenant_id: None,
    }
    .validate()
    .unwrap()
}

fn peer() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 50000))
}

fn make_gate(result: Result<Option<AuthContext>, AuthError>) -> AuthGate {
    AuthGate::with_policy(
        Arc::new(FakeValidator {
            token: "tofu_live_valid".to_string(),
            result,
        }),
        AuthMode::Private,
        false,
    )
}

#[tokio::test]
async fn protected_route_requires_a_credential() {
    let usage = context_with(&["usage"]);
    let gate = make_gate(Ok(Some(usage.clone())));
    assert_eq!(
        gate.authorize(
            &HeaderMap::new(),
            "GET",
            "/api/v4/usage",
            None,
            peer(),
            "front"
        )
        .await,
        GateDecision::Unauthorized
    );
    assert_eq!(
        gate.authorize(
            &header("Bearer tofu_live_unknown"),
            "GET",
            "/api/v4/usage",
            None,
            peer(),
            "front"
        )
        .await,
        GateDecision::Unauthorized
    );
    assert_eq!(
        gate.authorize(
            &header("Bearer tofu_live_valid"),
            "GET",
            "/api/v4/usage",
            None,
            peer(),
            "front"
        )
        .await,
        GateDecision::Allow(Some(usage))
    );
}

#[tokio::test]
async fn scope_and_admin_are_decided_from_the_generated_table() {
    let gate = make_gate(Ok(Some(context_with(&["chat"]))));
    assert_eq!(
        gate.authorize(
            &header("Bearer tofu_live_valid"),
            "GET",
            "/api/v4/usage",
            None,
            peer(),
            "front"
        )
        .await,
        GateDecision::Forbidden {
            missing_scope: "usage".to_string()
        }
    );
    let admin = local_admin_context();
    let gate = make_gate(Ok(Some(admin.clone())));
    assert_eq!(
        gate.authorize(
            &header("Bearer tofu_live_valid"),
            "GET",
            "/api/v4/oauth/subscriptions",
            None,
            peer(),
            "front"
        )
        .await,
        GateDecision::Allow(Some(admin))
    );
}

#[tokio::test]
async fn native_owner_applies_to_open_mode_grants_only() {
    let credential = AuthContext {
        owner_user_id: Some(9),
        ..context_with(&["usage"])
    };
    let validator: Arc<dyn CredentialValidator> = Arc::new(FakeValidator {
        token: "tofu_live_valid".to_string(),
        result: Ok(Some(credential.clone())),
    });
    let open = AuthGate::with_policy(Arc::clone(&validator), AuthMode::Open, false)
        .with_open_mode_owner(7)
        .unwrap();
    let expected = GateDecision::Allow(Some(open_mode_admin_context(7, None).unwrap()));
    for path in ["/", "/api/v4/model-routing"] {
        assert_eq!(
            open.authorize(&HeaderMap::new(), "GET", path, None, peer(), "localhost")
                .await,
            expected
        );
    }
    assert_eq!(
        open.authorize_push(&HeaderMap::new(), peer(), "localhost")
            .await,
        expected
    );
    assert!(open.with_open_mode_owner(u64::MAX).is_err());

    for mode in [AuthMode::Private, AuthMode::MultiUser] {
        let gate = AuthGate::with_policy(Arc::clone(&validator), mode, false)
            .with_open_mode_owner(7)
            .unwrap();
        assert_eq!(
            gate.authorize(
                &HeaderMap::new(),
                "GET",
                "/api/v4/usage",
                None,
                peer(),
                "localhost"
            )
            .await,
            GateDecision::Unauthorized
        );
        assert_eq!(
            gate.authorize(
                &header("Bearer tofu_live_valid"),
                "GET",
                "/api/v4/usage",
                None,
                peer(),
                "localhost",
            )
            .await,
            GateDecision::Allow(Some(credential.clone()))
        );
    }
}

#[tokio::test]
async fn open_mode_is_loopback_only_and_rejects_cross_site_writes() {
    let validator: Arc<dyn CredentialValidator> = Arc::new(FakeValidator {
        token: "tofu_live_valid".to_string(),
        result: Ok(Some(context_with(&["usage"]))),
    });
    let open = AuthGate::with_policy(Arc::clone(&validator), AuthMode::Open, false);
    let loopback = SocketAddr::from(([127, 0, 0, 1], 50000));
    let remote = SocketAddr::from(([192, 168, 1, 2], 50000));
    assert_eq!(
        open.authorize(
            &HeaderMap::new(),
            "GET",
            "/api/v4/usage",
            None,
            loopback,
            "front"
        )
        .await,
        GateDecision::Allow(Some(local_admin_context()))
    );
    assert_eq!(
        open.authorize(
            &HeaderMap::new(),
            "GET",
            "/api/v4/usage",
            None,
            remote,
            "front"
        )
        .await,
        GateDecision::Unauthorized
    );
    let allow_remote = AuthGate::with_policy(Arc::clone(&validator), AuthMode::Open, true);
    assert_eq!(
        allow_remote
            .authorize(
                &HeaderMap::new(),
                "GET",
                "/api/v4/usage",
                None,
                remote,
                "front"
            )
            .await,
        GateDecision::Allow(Some(local_admin_context()))
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::ORIGIN,
        http::HeaderValue::from_static("http://evil.test"),
    );
    assert_eq!(
        open.authorize(
            &headers,
            "POST",
            "/v1/chat/completions",
            None,
            loopback,
            "front"
        )
        .await,
        GateDecision::ForbiddenCrossSite
    );
}

#[tokio::test]
async fn bridge_paths_require_the_header_even_in_open_mode() {
    let bridge = context_with(&["agents:bridge"]);
    let open = AuthGate::with_policy(
        Arc::new(FakeValidator {
            token: "tofu_live_bridge".to_string(),
            result: Ok(Some(bridge.clone())),
        }),
        AuthMode::Open,
        true,
    );
    let loopback = SocketAddr::from(([127, 0, 0, 1], 50000));
    assert_eq!(
        open.authorize(
            &HeaderMap::new(),
            "POST",
            "/api/browser/poll",
            None,
            loopback,
            "front"
        )
        .await,
        GateDecision::Unauthorized
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-bridge-secret",
        http::HeaderValue::from_static("tofu_live_bridge"),
    );
    assert_eq!(
        open.authorize(
            &headers,
            "POST",
            "/api/browser/poll",
            None,
            loopback,
            "front"
        )
        .await,
        GateDecision::Allow(Some(bridge))
    );
    let mut wrong = HeaderMap::new();
    wrong.insert(
        "x-bridge-secret",
        http::HeaderValue::from_static("tofu_live_wrong"),
    );
    assert_eq!(
        open.authorize(&wrong, "POST", "/api/browser/poll", None, loopback, "front")
            .await,
        GateDecision::Unauthorized
    );
}

#[tokio::test]
async fn process_capability_is_scoped_to_the_desktop_poll() {
    let gate = make_gate(Ok(None)).with_process_agent_token(Some("launcher-token".into()));
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-bridge-secret",
        HeaderValue::from_static("launcher-token"),
    );
    assert_eq!(
        gate.authorize(&headers, "POST", "/api/desktop/poll", None, peer(), "front")
            .await,
        GateDecision::Allow(Some(crate::auth::process_agent_context()))
    );
    // The same capability cannot authenticate another bridge surface.
    assert_eq!(
        gate.authorize(&headers, "POST", "/api/browser/poll", None, peer(), "front")
            .await,
        GateDecision::Unauthorized
    );
    let disabled = make_gate(Ok(None));
    assert_eq!(
        disabled
            .authorize(&headers, "POST", "/api/desktop/poll", None, peer(), "front")
            .await,
        GateDecision::Unauthorized
    );
}

#[tokio::test]
async fn private_public_paths_accept_no_token_but_reject_a_bad_token() {
    let usage = context_with(&["usage"]);
    let gate = make_gate(Ok(Some(usage.clone())));
    let peer = peer();
    assert_eq!(
        gate.authorize(&HeaderMap::new(), "GET", "/api/health", None, peer, "front")
            .await,
        GateDecision::Allow(None)
    );
    assert_eq!(
        gate.authorize(
            &header("Bearer tofu_live_valid"),
            "GET",
            "/api/health",
            None,
            peer,
            "front"
        )
        .await,
        GateDecision::Allow(Some(usage))
    );
    assert_eq!(
        gate.authorize(
            &header("Bearer tofu_live_bad"),
            "GET",
            "/api/health",
            None,
            peer,
            "front"
        )
        .await,
        GateDecision::Unauthorized
    );
}

#[tokio::test]
async fn storage_failure_is_unavailable_not_unauthorized() {
    let gate = make_gate(Err(AuthError::Storage("database_timeout".to_string())));
    assert_eq!(
        gate.authorize(
            &header("Bearer tofu_live_valid"),
            "GET",
            "/api/v4/usage",
            None,
            peer(),
            "front"
        )
        .await,
        GateDecision::Unavailable {
            code: "database_timeout".to_string()
        }
    );
    assert_eq!(
        gate.authorize(
            &HeaderMap::new(),
            "GET",
            "/api/v4/nope",
            None,
            peer(),
            "front"
        )
        .await,
        GateDecision::NotFound
    );
    assert_eq!(
        gate.authorize(
            &HeaderMap::new(),
            "GET",
            "/api/health",
            None,
            peer(),
            "front"
        )
        .await,
        GateDecision::Allow(None)
    );
}

#[test]
fn token_hash_and_prefix_are_python_compatible() {
    assert_eq!(
        sha256_hex("tofu_live_abc"),
        "f360d3ae5ad2e941106832ef9843dd64e89bb523cfb164e01bebd6425cf279ab"
    );
    assert!(["tofu_live_", "tofu_admin_"]
        .iter()
        .any(|prefix| "tofu_live_x".starts_with(prefix)));
    assert!(context_from_row(&json!({
        "id": "key",
        "name": "name",
        "scopes": ["usage"],
        "rate_limit_rpm": 1,
        "rate_limit_tpd": 2,
        "owner_user_id": 7,
        "account_user_id": "",
        "tenant_id": null
    }))
    .is_ok());
}

#[test]
fn open_mode_shell_grant_follows_mode_and_peer_policy() {
    let validator = || {
        Arc::new(FakeValidator {
            token: "tofu_live_valid".to_string(),
            result: Ok(None),
        }) as Arc<dyn CredentialValidator>
    };
    let open = AuthGate::with_policy(validator(), AuthMode::Open, false);
    assert!(open.open_mode_grants_shell(peer()));
    assert!(!open.open_mode_grants_shell(SocketAddr::from(([192, 168, 1, 7], 50000))));
    let open_remote = AuthGate::with_policy(validator(), AuthMode::Open, true);
    assert!(open_remote.open_mode_grants_shell(SocketAddr::from(([192, 168, 1, 7], 50000))));
    let private = AuthGate::with_policy(validator(), AuthMode::Private, true);
    assert!(!private.open_mode_grants_shell(peer()));
}

#[tokio::test]
async fn open_mode_rejects_explicit_invalid_credentials_on_http_and_push() {
    let validator: Arc<dyn CredentialValidator> = Arc::new(FakeValidator {
        token: "tofu_live_valid".to_string(),
        result: Ok(Some(context_with(&["conversations", "usage"]))),
    });
    let open = AuthGate::with_policy(validator, AuthMode::Open, false);

    // Invalid Bearer token must return 401 rather than upgrading to open_mode_admin.
    assert_eq!(
        open.authorize(
            &header("Bearer tofu_live_revoked"),
            "GET",
            "/api/v4/usage",
            None,
            peer(),
            "localhost"
        )
        .await,
        GateDecision::Unauthorized
    );
    assert_eq!(
        open.authorize_push(&header("Bearer tofu_live_revoked"), peer(), "localhost")
            .await,
        GateDecision::Unauthorized
    );

    // Valid token still returns that token's own principal (not open_mode_admin).
    let (decision, source, _) = open
        .authorize_with_source(
            &header("Bearer tofu_live_valid"),
            "GET",
            "/api/v4/usage",
            None,
            peer(),
            "localhost",
        )
        .await;
    assert_eq!(source, Source::Header);
    assert!(matches!(decision, GateDecision::Allow(Some(ctx)) if !ctx.via_open_mode));
}

#[tokio::test]
async fn async_inflight_leader_abort_does_not_poison_concurrent_followers() {
    use tokio::sync::Notify;

    struct BarrierValidator {
        started: Arc<Notify>,
        release: Arc<Notify>,
        ctx: AuthContext,
    }
    impl CredentialValidator for BarrierValidator {
        fn validate(&self, _token: &str) -> Result<Option<AuthContext>, AuthError> {
            Ok(Some(self.ctx.clone()))
        }
        fn validate_async(
            &self,
            _token: &str,
        ) -> Option<
            std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<
                                (Option<AuthContext>, Option<AsyncDeferredTouch>),
                                AuthError,
                            >,
                        > + Send
                        + '_,
                >,
            >,
        > {
            let started = Arc::clone(&self.started);
            let release = Arc::clone(&self.release);
            let ctx = self.ctx.clone();
            Some(Box::pin(async move {
                started.notify_waiters();
                release.notified().await;
                Ok((Some(ctx), None))
            }))
        }
    }

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let expected = context_with(&["usage"]);
    let gate = Arc::new(AuthGate::with_policy(
        Arc::new(BarrierValidator {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            ctx: expected.clone(),
        }),
        AuthMode::Private,
        false,
    ));

    let leader_gate = Arc::clone(&gate);
    let leader = tokio::spawn(async move {
        leader_gate
            .authorize(
                &header("Bearer tofu_live_shared"),
                "GET",
                "/api/v4/usage",
                None,
                peer(),
                "front",
            )
            .await
    });
    started.notified().await;

    let follower_gate = Arc::clone(&gate);
    let follower = tokio::spawn(async move {
        follower_gate
            .authorize(
                &header("Bearer tofu_live_shared"),
                "GET",
                "/api/v4/usage",
                None,
                peer(),
                "front",
            )
            .await
    });
    tokio::task::yield_now().await;

    // Abort the leader HTTP request mid-flight.
    leader.abort();
    let _ = leader.await;

    // Release validation: the healthy follower must still receive Allow, never 503.
    release.notify_waiters();
    assert_eq!(follower.await.unwrap(), GateDecision::Allow(Some(expected)));
}
