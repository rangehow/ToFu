//! Resolve the OpenAI-compatible chat front door through the owned route catalog.

use super::{resolve_secret_plaintext, NativeRoutes, ResolvedProviderTarget};
use serde_json::Value;
use tofu_model_routing::domain::{NativeModelSelection, ProviderOfferingRef};
use tofu_model_routing::native_route::{
    capability_routes_for_authority, native_route_finalize, native_route_prepare,
};
use tofu_model_routing::selection::CompiledAuthority;
use tofu_model_routing::traversal::{compile_candidates, CompileOptions};

pub(super) async fn resolve(
    routes: &NativeRoutes,
    row: &Value,
    owner: i64,
    tenant: &str,
    requested_model: Option<&str>,
    preferred_provider: Option<&str>,
    structured: Option<&NativeModelSelection>,
) -> Result<ResolvedProviderTarget, String> {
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
    let options = CompileOptions {
        required_capabilities: vec!["text".into()],
        required_protocols: ["openai", "anthropic", "local"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        required_context: 1,
        price_currency: "USD".into(),
        now: crate::routes::now_seconds(),
        ..CompileOptions::default()
    };
    let selections = if let Some(structured) = structured {
        vec![structured.clone()]
    } else {
        let choices = capability_routes_for_authority(
            &authority,
            "text",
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
            let candidate = candidate.to_json();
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
            let protocol = metadata["protocol"].as_str().ok_or_else(unavailable)?;
            let base = prepared["base_url"].as_str().ok_or_else(unavailable)?;
            let suffix = if protocol == "anthropic" {
                "/messages"
            } else {
                "/chat/completions"
            };
            let endpoint = if base.ends_with(suffix) {
                base
            } else {
                private["endpoint"].as_str().ok_or_else(unavailable)?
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
                base_url: endpoint.to_owned(),
                protocol: protocol.to_owned(),
                api_key: String::new(),
                extra_headers,
            });
        }
    }
    Err(unavailable())
}
