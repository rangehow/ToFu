//! One tool-free provider exchange after the domain has admitted its wallet effect.

use http::Uri;
use std::{collections::HashMap, net::IpAddr, sync::Arc};
use tofu_core_rs::engine::{
    cancel::CancelToken,
    ports::ProviderRequest,
    provider_routing::{ProviderDialect, ResolvedProviderRoute},
    provider_wire::{
        ResilientStreamingProvider, RetryBackoffConfig, StreamingTransportPort, WireEndpointTarget,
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
                    .is_ok_and(|ip| ip.is_loopback())
        });
    route.dialect == ProviderDialect::Chat
        && authority_revision == Some(route.revision)
        && uri
            .authority()
            .is_some_and(|part| !part.as_str().contains('@'))
        && (uri.scheme_str() == Some("https")
            || (uri.scheme_str() == Some("http") && trusted_loopback))
}

pub(crate) fn invoke(
    route: ResolvedProviderRoute,
    output_tokens: u64,
    transport: Arc<dyn StreamingTransportPort>,
    lineage: &str,
    trace_id: String,
    messages: Vec<Message>,
    cancel: &CancelToken,
) -> (ProviderOutcome, bool) {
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
        circuit_breaker: None,
        wire_extras: None,
        oauth_manager: None,
        // Unattributed: `invoke` accepts no owner_user_id and runs without a circuit_breaker.
        owner_user_id: 0,
    };
    let (outcome, evidence) = provider.stream_metered_chat_with_evidence(
        &ProviderRequest::new(model, messages, 1, true),
        &mut |_| {},
        cancel,
        output_tokens,
    );
    (outcome, evidence.entered_transport)
}
