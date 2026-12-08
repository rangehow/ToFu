//! Resolve the OpenAI-compatible chat front door through the owned route catalog.

use super::{resolve_secret_plaintext, NativeRoutes, PaidChatRoute, ResolvedProviderTarget};
use serde_json::Value;
use tofu_model_routing::domain::{NativeModelSelection, ProviderOfferingRef};
use tofu_model_routing::native_route::{
    capability_routes_for_authority, native_route_finalize, native_route_prepare,
};
use tofu_model_routing::selection::CompiledAuthority;
use tofu_model_routing::traversal::{compile_candidates, CompileOptions};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RoutePolicy {
    Owned,
    FreeLocal,
    ExplicitZeroLocal,
    ExplicitZeroOwned,
    PaidLocal,
    PaidHeadlessLocal,
}

pub(super) async fn resolve(
    routes: &NativeRoutes,
    row: &Value,
    owner: i64,
    tenant: &str,
    requested_model: Option<&str>,
    preferred_provider: Option<&str>,
    structured: Option<&NativeModelSelection>,
    policy: RoutePolicy,
    capability: &str,
) -> Result<ResolvedProviderTarget, String> {
    let local_only = !matches!(policy, RoutePolicy::Owned | RoutePolicy::ExplicitZeroOwned);
    let free_only = matches!(
        policy,
        RoutePolicy::FreeLocal | RoutePolicy::ExplicitZeroLocal | RoutePolicy::ExplicitZeroOwned
    );
    let paid = matches!(
        policy,
        RoutePolicy::PaidLocal | RoutePolicy::PaidHeadlessLocal
    );
    let anthropic_paid = policy == RoutePolicy::PaidHeadlessLocal;
    let model = requested_model
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let provider = preferred_provider
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let unavailable = || "No authorized chat route is configured for this model.".to_owned();
    let revision = row["revision"].as_i64().ok_or_else(unavailable)?;
    let authority =
        CompiledAuthority::from_normalized(row["document"].clone()).map_err(|_| unavailable())?;
    let (capability, protocols): (&str, &[&str]) = if capability == "tts" {
        ("tts", &["openai", "local"])
    } else {
        ("text", &["openai", "anthropic", "local"])
    };
    let options = CompileOptions {
        required_capabilities: vec![capability.into()],
        required_protocols: protocols
            .iter()
            .map(|protocol| (*protocol).to_owned())
            .collect(),
        required_context: 1,
        max_input_price: free_only.then_some(0.0),
        max_output_price: free_only.then_some(0.0),
        price_currency: "USD".into(),
        now: crate::routes::now_seconds(),
        ..CompileOptions::default()
    };
    let selections = if let Some(structured) = structured {
        vec![structured.clone()]
    } else {
        let choices = capability_routes_for_authority(
            &authority,
            capability,
            &options.required_protocols,
            options.now,
        )
        .map_err(|_| unavailable())?;

        choices
            .into_iter()
            .filter_map(|choice| {
                let (Some(provider_id), Some(offering_id)) = (
                    choice["provider_id"].as_str(),
                    choice["offering_id"].as_str(),
                ) else {
                    return None;
                };
                if !provider.is_none_or(|preferred| provider_id.eq_ignore_ascii_case(preferred))
                    || !model.is_none_or(|requested| {
                        ["model_id", "wire_model_id", "offering_id"]
                            .iter()
                            .any(|&key| {
                                choice[key]
                                    .as_str()
                                    .is_some_and(|id| id.eq_ignore_ascii_case(requested))
                            })
                    })
                {
                    return None;
                }
                Some(NativeModelSelection {
                    model: None,
                    provider_offering: Some(ProviderOfferingRef {
                        provider_id: provider_id.to_owned(),
                        offering_id: offering_id.to_owned(),
                    }),
                    preferred_provider_id: provider_id.to_owned(),
                })
            })
            .collect()
    };
    for selection in selections {
        let candidates = compile_candidates(&authority, &selection, &options, None)
            .map_err(|_| unavailable())?;
        for candidate in candidates.candidates {
            if free_only {
                let price = &candidate.offering["actual_pricing"];
                if price["currency"].as_str() != Some("USD")
                    || price["input"].as_f64() != Some(0.0)
                    || price["output"].as_f64() != Some(0.0)
                {
                    continue;
                }
                if capability == "tts"
                    && !candidate
                        .model
                        .as_ref()
                        .is_some_and(super::speech::permits_free_speech)
                {
                    continue;
                }
            }
            let candidate = candidate.to_json();
            if paid
                || matches!(
                    policy,
                    RoutePolicy::ExplicitZeroLocal | RoutePolicy::ExplicitZeroOwned
                )
            {
                let Some(rates) = tofu_contracts::direct_model_pricing::usd_rates(
                    &candidate["offering"]["actual_pricing"],
                ) else {
                    continue;
                };
                if (rates == [0.0; 4]) == paid {
                    continue;
                }
            }
            let Ok(prepared) = native_route_prepare(
                std::slice::from_ref(&candidate),
                owner,
                tenant,
                revision,
                false,
                None,
            ) else {
                continue;
            };
            if local_only {
                let host = prepared["base_url"]
                    .as_str()
                    .and_then(|base| url::Url::parse(base).ok());
                let loopback =
                    host.as_ref()
                        .and_then(url::Url::host)
                        .is_some_and(|host| match host {
                            url::Host::Ipv4(ip) => ip.is_loopback(),
                            url::Host::Ipv6(ip) => ip.is_loopback(),
                            url::Host::Domain(host) => host == "localhost",
                        });
                let local_protocol =
                    matches!(prepared["protocol"].as_str(), Some("openai" | "local"))
                        || (anthropic_paid && prepared["protocol"] == "anthropic");
                if !loopback
                    || !local_protocol
                    || candidate["credential"]["kind"] != "local_identity"
                    || prepared["secret_reference"]
                        .as_str()
                        .is_some_and(|secret| !secret.is_empty())
                {
                    continue;
                }
            }
            let reference = prepared["secret_reference"].as_str().unwrap_or_default();
            let secret = if reference.is_empty() {
                None
            } else {
                let Some(secret) = resolve_secret_plaintext(
                    routes.route_store(),
                    &routes.config_dir(),
                    owner,
                    tenant,
                    reference,
                )
                .await
                else {
                    continue;
                };
                Some(secret)
            };
            let config = prepared["metadata"].as_object().ok_or_else(unavailable)?;
            let headers = prepared["headers"].as_object().ok_or_else(unavailable)?;
            let Ok(binding) = native_route_finalize(
                &candidate,
                prepared["base_url"].as_str().unwrap_or_default(),
                headers,
                config,
                secret.as_deref(),
                owner,
                tenant,
                revision,
                &[],
                false,
                None,
            ) else {
                continue;
            };

            let metadata = &binding["metadata"];
            let private = &binding["private"];
            if local_only && (metadata["local_inference"] != true || !private["oauth"].is_null()) {
                continue;
            }
            let protocol = metadata["protocol"].as_str().ok_or_else(unavailable)?;
            let paid_chat = if paid {
                if !(protocol == "openai" || (anthropic_paid && protocol == "anthropic")) {
                    continue;
                }
                let Some(output_limit) = metadata["max_output_tokens"]
                    .as_u64()
                    .filter(|limit| *limit > 0)
                else {
                    continue;
                };
                Some(PaidChatRoute {
                    revision: u64::try_from(revision).map_err(|_| unavailable())?,
                    offering: metadata["offering_id"]
                        .as_str()
                        .ok_or_else(unavailable)?
                        .to_owned(),
                    deployment: metadata["deployment_id"]
                        .as_str()
                        .ok_or_else(unavailable)?
                        .to_owned(),
                    output_limit,
                })
            } else {
                None
            };
            let base = prepared["base_url"].as_str().ok_or_else(unavailable)?;
            let suffix = if protocol == "anthropic" {
                "/messages"
            } else {
                "/chat/completions"
            };
            let endpoint = if capability == "tts" {
                base.to_owned()
            } else if matches!(protocol, "openai" | "local") && private["oauth"].is_null() {
                tofu_core_utils::provider_endpoint::openai_chat(base)
            } else if base.ends_with(suffix) {
                base.to_owned()
            } else {
                private["endpoint"]
                    .as_str()
                    .ok_or_else(unavailable)?
                    .to_owned()
            };
            let extra_headers = private["headers"]
                .as_object()
                .ok_or_else(unavailable)?
                .iter()
                .filter(|(name, _)| {
                    !name.eq_ignore_ascii_case("content-type")
                        && !name.eq_ignore_ascii_case("accept")
                })
                .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
                .collect();
            return Ok(ResolvedProviderTarget {
                model_id: metadata["logical_model"]
                    .as_str()
                    .ok_or_else(unavailable)?
                    .to_owned(),
                wire_model: metadata["wire_model"]
                    .as_str()
                    .ok_or_else(unavailable)?
                    .to_owned(),
                provider_id: metadata["provider_id"]
                    .as_str()
                    .ok_or_else(unavailable)?
                    .to_owned(),
                base_url: endpoint,
                protocol: protocol.to_owned(),
                api_key: String::new(),
                extra_headers,
                paid_chat,
            });
        }
    }
    Err(unavailable())
}
