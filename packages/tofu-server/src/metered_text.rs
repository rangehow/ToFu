//! One tool-free provider exchange after the domain has admitted its wallet effect.

use http::Uri;
use std::{collections::HashMap, net::IpAddr, sync::Arc};
use tofu_core_rs::engine::{
    cancel::CancelToken,
    oauth::OAuthTokenManager,
    ports::ProviderRequest,
    provider_routing::{ProviderDialect, ResolvedProviderRoute},
    provider_wire::{
        ProviderCircuitBreaker, ResilientStreamingProvider, RetryBackoffConfig,
        StreamingTransportPort, WireEndpointTarget,
    },
    types::{Message, ProviderOutcome},
};

pub(crate) fn verified_chat_route(
    route: &ResolvedProviderRoute,
    authority_revision: Option<u64>,
) -> bool {
    let Ok(uri) = route.base_url.parse::<Uri>() else {
        return false;
    };
    let trusted_loopback = route.keyless_local
        && route.api_key.is_empty()
        && route.extra_headers.is_empty()
        && uri.host().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<IpAddr>()
                    .is_ok_and(tofu_contracts::net::is_loopback_or_mapped)
        });
    route.dialect == ProviderDialect::Chat
        && authority_revision == Some(route.revision)
        && uri
            .authority()
            .is_some_and(|part| !part.as_str().contains('@'))
        && (uri.scheme_str() == Some("https")
            || (uri.scheme_str() == Some("http") && trusted_loopback))
}

pub(crate) struct InvokeRequest<'a> {
    pub(crate) owner_user_id: u64,
    pub(crate) route: ResolvedProviderRoute,
    pub(crate) output_tokens: u64,
    pub(crate) transport: Arc<dyn StreamingTransportPort>,
    pub(crate) lineage: &'a str,
    pub(crate) trace_id: String,
    pub(crate) messages: Vec<Message>,
    pub(crate) cancel: &'a CancelToken,
    pub(crate) circuit_breaker: Option<Arc<ProviderCircuitBreaker>>,
    pub(crate) oauth_manager: Option<Arc<OAuthTokenManager>>,
}

#[allow(clippy::too_many_arguments)]
fn build_provider(
    owner_user_id: u64,
    route: ResolvedProviderRoute,
    output_tokens: u64,
    transport: Arc<dyn StreamingTransportPort>,
    lineage: &str,
    trace_id: String,
    circuit_breaker: Option<Arc<ProviderCircuitBreaker>>,
    oauth_manager: Option<Arc<OAuthTokenManager>>,
) -> (
    String,
    ResilientStreamingProvider<Arc<dyn StreamingTransportPort>>,
) {
    let model = route.logical_model_id.clone();
    let mut target = WireEndpointTarget::from_resolved(route, output_tokens);
    // The caller reserved this cap against the verified price and context.
    target.max_tokens = output_tokens;
    let provider = ResilientStreamingProvider {
        routes: HashMap::from([(model.clone(), vec![target])]),
        transport,
        retry: RetryBackoffConfig::default(),
        tools: None,
        temperature: Some(0.0),
        reasoning: Some(serde_json::json!({"thinking_enabled":false})),
        lineage: lineage.into(),
        working_dir: String::new(),
        trace_id,
        sleep_fn: None,
        circuit_breaker,
        wire_extras: None,
        oauth_manager,
        owner_user_id,
        lazy_fallback_routes: None,
    };
    (model, provider)
}

pub(crate) fn invoke(request: InvokeRequest<'_>) -> (ProviderOutcome, bool) {
    let (model, provider) = build_provider(
        request.owner_user_id,
        request.route,
        request.output_tokens,
        request.transport,
        request.lineage,
        request.trace_id,
        request.circuit_breaker,
        request.oauth_manager,
    );
    let (outcome, evidence) = provider.stream_metered_chat_with_evidence(
        &ProviderRequest::new(model, request.messages, 1, true),
        &mut |_| {},
        request.cancel,
        request.output_tokens,
    );
    (outcome, evidence.entered_transport)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{seed_local_routing, TestAuthority};
    use serde_json::json;
    use tofu_core_rs::engine::provider_routing::{RouteLookup, StorageProviderResolver};

    fn sample_local_route() -> ResolvedProviderRoute {
        let authority = TestAuthority::start(1);
        let client = authority.client();
        let cfg_dir = tempfile::tempdir().expect("config dir");
        std::fs::write(cfg_dir.path().join("server_config.json"), "{}").expect("config");
        seed_local_routing(
            &client,
            1,
            "",
            "local-chat",
            &["text"],
            json!({
                "currency": "USD",
                "input_per_million": 0.0,
                "output_per_million": 0.0
            }),
            8_192,
            1_024,
        );
        let lookup = RouteLookup::for_model(1, "local-chat");
        StorageProviderResolver::for_storage_client(client, cfg_dir.path().to_path_buf())
            .resolve(&lookup)
            .expect("resolve local route")
    }

    #[test]
    fn verified_chat_route_treats_ipv4_mapped_loopback_as_loopback() {
        let base = sample_local_route();
        let rev = Some(base.revision);

        for allowed in [
            "http://127.0.0.1:11434/v1",
            "http://[::1]:11434/v1",
            "http://[::ffff:127.0.0.1]:11434/v1",
            "http://[::ffff:127.0.0.2]:11434/v1",
            "http://localhost:11434/v1",
        ] {
            let mut route = base.clone();
            route.base_url = allowed.to_owned();
            assert!(
                verified_chat_route(&route, rev),
                "expected loopback route accepted: {allowed}"
            );
        }

        for rejected in [
            "http://[::ffff:1.1.1.1]:11434/v1",
            "http://[::ffff:10.0.0.1]:11434/v1",
            "http://user@[::ffff:127.0.0.1]:11434/v1",
            "ftp://[::ffff:127.0.0.1]:11434/v1",
        ] {
            let mut route = base.clone();
            route.base_url = rejected.to_owned();
            assert!(
                !verified_chat_route(&route, rev),
                "expected non-loopback/invalid HTTP route rejected: {rejected}"
            );
        }

        let mut non_local = base.clone();
        non_local.base_url = "http://[::ffff:127.0.0.1]:11434/v1".to_owned();
        non_local.keyless_local = false;
        assert!(!verified_chat_route(&non_local, rev));

        let mut with_key = base;
        with_key.base_url = "http://[::ffff:127.0.0.1]:11434/v1".to_owned();
        with_key.api_key = "secret".to_owned();
        assert!(!verified_chat_route(&with_key, rev));
    }

    #[test]
    fn invoke_forwards_non_zero_owner_user_id() {
        use tofu_core_rs::engine::provider_wire::{StreamingHttpBody, TransportFailure};
        use tofu_core_rs::engine::types::Role;
        use tofu_core_rs::wire::SealedRequest;

        struct CancelledTransport;
        impl StreamingTransportPort for CancelledTransport {
            fn open_stream(
                &self,
                _request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                Err(TransportFailure::Cancelled)
            }
        }

        let route = sample_local_route();
        let transport: Arc<dyn StreamingTransportPort> = Arc::new(CancelledTransport);
        let (model, provider) = build_provider(
            42,
            route.clone(),
            128,
            Arc::clone(&transport),
            "metered_test",
            "trace-owner-42".into(),
            None,
            None,
        );
        assert_eq!(model, "local-chat");
        assert_eq!(provider.owner_user_id, 42);

        let cancel = CancelToken::new();
        let (outcome, entered) = invoke(InvokeRequest {
            owner_user_id: 42,
            route,
            output_tokens: 128,
            transport,
            lineage: "metered_test",
            trace_id: "trace-owner-42".into(),
            messages: vec![Message::text(Role::User, "ping")],
            cancel: &cancel,
            circuit_breaker: None,
            oauth_manager: None,
        });
        assert!(entered);
        assert!(matches!(outcome, ProviderOutcome::Cancelled { .. }));
    }
}
