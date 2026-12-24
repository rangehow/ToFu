//! Resolve the OpenAI-compatible chat front door through the owned route catalog.

use super::{resolve_secret_plaintext, NativeRoutes, PaidChatRoute, ResolvedProviderTarget};
use serde_json::Value;
use tofu_model_routing::capability_rank::load_cached_aa_snapshot;
use tofu_model_routing::domain::{NativeModelSelection, ProviderOfferingRef};
use tofu_model_routing::native_route::{
    capability_routes_for_authority_with_intelligence, native_route_finalize, native_route_prepare,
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

#[allow(clippy::too_many_arguments)]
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
    resolve_inner(
        routes,
        row,
        owner,
        tenant,
        requested_model,
        preferred_provider,
        structured,
        policy,
        capability,
        false,
        1,
    )
    .await?
    .into_iter()
    .next()
    .ok_or_else(|| "No authorized chat route is configured for this model.".to_owned())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn resolve_candidates(
    routes: &NativeRoutes,
    row: &Value,
    owner: i64,
    tenant: &str,
    requested_model: Option<&str>,
    preferred_provider: Option<&str>,
    structured: Option<&NativeModelSelection>,
    policy: RoutePolicy,
    capability: &str,
) -> Result<Vec<ResolvedProviderTarget>, String> {
    resolve_inner(
        routes,
        row,
        owner,
        tenant,
        requested_model,
        preferred_provider,
        structured,
        policy,
        capability,
        true,
        usize::MAX,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn resolve_inner(
    routes: &NativeRoutes,
    row: &Value,
    owner: i64,
    tenant: &str,
    requested_model: Option<&str>,
    preferred_provider: Option<&str>,
    structured: Option<&NativeModelSelection>,
    policy: RoutePolicy,
    capability: &str,
    include_gemini: bool,
    max_results: usize,
) -> Result<Vec<ResolvedProviderTarget>, String> {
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
    } else if capability == "cheap" {
        if include_gemini {
            ("cheap", &["openai", "anthropic", "gemini", "local"])
        } else {
            ("cheap", &["openai", "anthropic", "local"])
        }
    } else if include_gemini {
        ("text", &["openai", "anthropic", "gemini", "local"])
    } else {
        ("text", &["openai", "anthropic", "local"])
    };
    let now = crate::routes::now_seconds();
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
        now,
        health_now: Some(now),
        ..CompileOptions::default()
    };
    let selections = if let Some(structured) = structured {
        vec![structured.clone()]
    } else {
        let aa_snapshot = load_cached_aa_snapshot(&routes.config_dir(), options.now);
        let choices = capability_routes_for_authority_with_intelligence(
            &authority,
            capability,
            &options.required_protocols,
            options.now,
            aa_snapshot.as_deref(),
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
    if selections.is_empty() {
        return Err(unavailable());
    }
    let mut health = routes.route_health_for_owner(owner, tenant).await;
    let mut resolved: Vec<ResolvedProviderTarget> = Vec::new();
    for selection in selections {
        let candidates = compile_candidates(&authority, &selection, &options, Some(&mut health))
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
                            url::Host::Ipv4(ip) => {
                                tofu_contracts::net::is_loopback_or_mapped(std::net::IpAddr::V4(ip))
                            }
                            url::Host::Ipv6(ip) => {
                                tofu_contracts::net::is_loopback_or_mapped(std::net::IpAddr::V6(ip))
                            }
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
            let endpoint = if capability == "tts" || protocol == "gemini" {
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
            let extra_headers: Vec<(String, String)> = private["headers"]
                .as_object()
                .ok_or_else(unavailable)?
                .iter()
                .filter(|(name, _)| {
                    !name.eq_ignore_ascii_case("content-type")
                        && !name.eq_ignore_ascii_case("accept")
                })
                .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
                .collect();
            if include_gemini && metadata["local_inference"] != true {
                // Headless text requests cannot mint OAuth/companion tokens on the fly;
                // skip remote cloud candidates that finalized without any auth header.
                let has_auth_header = extra_headers.iter().any(|(name, val)| {
                    !val.trim().is_empty()
                        && (name.eq_ignore_ascii_case("authorization")
                            || name.eq_ignore_ascii_case("x-api-key")
                            || name.eq_ignore_ascii_case("x-goog-api-key")
                            || name.eq_ignore_ascii_case("api-key"))
                });
                if !has_auth_header {
                    continue;
                }
            }
            let target = ResolvedProviderTarget {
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
            };
            if !resolved.iter().any(|existing| {
                existing.provider_id == target.provider_id
                    && existing.wire_model == target.wire_model
                    && existing.base_url == target.base_url
            }) {
                resolved.push(target);
                if resolved.len() >= max_results {
                    return Ok(resolved);
                }
            }
        }
    }
    if resolved.is_empty() {
        Err(unavailable())
    } else {
        Ok(resolved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Map};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tofu_resource_fabric::supply::{SupplyHealthLedger, SUPPLY_HEALTH_NAMESPACE};

    struct Store {
        records: Mutex<HashMap<(String, String), Value>>,
    }

    impl crate::routes::ApiStoragePort for Store {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            if operation == "record.get" {
                let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                let key = payload["key"].as_str().unwrap_or("").to_owned();
                if let Some(val) = self.records.lock().unwrap().get(&(ns.clone(), key.clone())) {
                    return Ok(json!({ "namespace": ns, "key": key, "value": val, "version": 1 }));
                }
            }
            Ok(Value::Null)
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            Ok(json!({ "ok": true }))
        }
    }

    #[tokio::test]
    async fn resolve_skips_durably_exhausted_primary_credential_for_owner() {
        let now_ms = crate::routes::now_millis();
        let mut ledger = SupplyHealthLedger::default();
        ledger.record_quota_exhausted_until(
            SupplyHealthLedger::credential_supply_id("prov_a", "cred_a", ""),
            "quota exhausted",
            Some(now_ms + 2 * 86_400_000),
            now_ms,
        );
        let mut records = HashMap::new();
        records.insert(
            (
                SUPPLY_HEALTH_NAMESPACE.to_owned(),
                SupplyHealthLedger::storage_key(1),
            ),
            serde_json::to_value(&ledger).unwrap(),
        );
        let routes = NativeRoutes::with_store(Arc::new(Store {
            records: Mutex::new(records),
        }));
        let row = json!({
            "revision": 1,
            "document": {
                "contract_version": "tofu.model-routing/v2",
                "creators": [{ "creator_id": "openai", "name": "OpenAI" }],
                "models": [{
                    "creator_id": "openai",
                    "model_id": "gpt-test",
                    "capabilities": ["text"],
                    "context_window": 128000,
                    "quality_rank": 90
                }],
                "providers": [
                    { "provider_id": "prov_a", "name": "Primary", "scope": "public" },
                    { "provider_id": "prov_b", "name": "Backup", "scope": "public" }
                ],
                "provider_accesses": [
                    { "provider_access_id": "acc_a", "provider_id": "prov_a", "enabled": true },
                    { "provider_access_id": "acc_b", "provider_id": "prov_b", "enabled": true }
                ],
                "connections": [
                    { "connection_id": "conn_a", "provider_access_id": "acc_a", "base_url": "http://127.0.0.1:19981/v1", "protocol": "openai", "enabled": true, "priority": 1 },
                    { "connection_id": "conn_b", "provider_access_id": "acc_b", "base_url": "http://127.0.0.1:19982/v1", "protocol": "openai", "enabled": true, "priority": 2 }
                ],
                "credentials": [
                    {
                        "credential_id": "cred_a",
                        "provider_access_id": "acc_a",
                        "kind": "local_identity",
                        "enabled": true,
                        "authorization": {
                            "connection_ids": ["conn_a"],
                            "models": [{ "creator_id": "openai", "model_id": "gpt-test" }]
                        }
                    },
                    {
                        "credential_id": "cred_b",
                        "provider_access_id": "acc_b",
                        "kind": "local_identity",
                        "enabled": true,
                        "authorization": {
                            "connection_ids": ["conn_b"],
                            "models": [{ "creator_id": "openai", "model_id": "gpt-test" }]
                        }
                    }
                ],
                "offerings": [
                    {
                        "offering_id": "off_a",
                        "provider_access_id": "acc_a",
                        "identity_state": "confirmed",
                        "model": { "creator_id": "openai", "model_id": "gpt-test" },
                        "capabilities": ["text"],
                        "context_window": 128000,
                        "enabled": true,
                        "stale": false,
                        "priority": 1
                    },
                    {
                        "offering_id": "off_b",
                        "provider_access_id": "acc_b",
                        "identity_state": "confirmed",
                        "model": { "creator_id": "openai", "model_id": "gpt-test" },
                        "capabilities": ["text"],
                        "context_window": 128000,
                        "enabled": true,
                        "stale": false,
                        "priority": 2
                    }
                ],
                "deployments": [
                    { "deployment_id": "dep_a", "offering_id": "off_a", "connection_id": "conn_a", "wire_model_id": "gpt-test", "priority": 1 },
                    { "deployment_id": "dep_b", "offering_id": "off_b", "connection_id": "conn_b", "wire_model_id": "gpt-test", "priority": 2 }
                ],
                "revocation_history": []
            }
        });

        let owner1 = resolve(
            &routes,
            &row,
            1,
            "",
            Some("gpt-test"),
            None,
            None,
            RoutePolicy::Owned,
            "text",
        )
        .await
        .expect("owner 1 falls back to prov_b");
        assert_eq!(owner1.provider_id, "prov_b");

        let owner2 = resolve(
            &routes,
            &row,
            2,
            "",
            Some("gpt-test"),
            None,
            None,
            RoutePolicy::Owned,
            "text",
        )
        .await
        .expect("owner 2 keeps prov_a");
        assert_eq!(owner2.provider_id, "prov_a");
    }

    #[tokio::test]
    async fn resolve_free_local_handles_ipv4_mapped_loopback() {
        let routes = NativeRoutes::with_store(Arc::new(Store {
            records: Mutex::new(HashMap::new()),
        }));
        let authority_for = |base_url: &str| {
            json!({
                "revision": 1,
                "document": {
                    "contract_version": "tofu.model-routing/v2",
                    "creators": [{ "creator_id": "local", "name": "Local" }],
                    "models": [{
                        "creator_id": "local",
                        "model_id": "local-test",
                        "capabilities": ["text"],
                        "context_window": 8192,
                        "quality_rank": 50
                    }],
                    "providers": [{ "provider_id": "prov_local", "name": "Local", "scope": "local" }],
                    "provider_accesses": [{ "provider_access_id": "acc_local", "provider_id": "prov_local", "enabled": true }],
                    "connections": [{
                        "connection_id": "conn_local",
                        "provider_access_id": "acc_local",
                        "base_url": base_url,
                        "protocol": "openai",
                        "enabled": true,
                        "priority": 1
                    }],
                    "credentials": [{
                        "credential_id": "cred_local",
                        "provider_access_id": "acc_local",
                        "kind": "local_identity",
                        "enabled": true,
                        "authorization": {
                            "connection_ids": ["conn_local"],
                            "models": [{ "creator_id": "local", "model_id": "local-test" }]
                        }
                    }],
                    "offerings": [{
                        "offering_id": "off_local",
                        "provider_access_id": "acc_local",
                        "identity_state": "confirmed",
                        "model": { "creator_id": "local", "model_id": "local-test" },
                        "capabilities": ["text"],
                        "context_window": 8192,
                        "enabled": true,
                        "stale": false,
                        "priority": 1,
                        "actual_pricing": {
                            "currency": "USD",
                            "unit": "per_million_tokens",
                            "input": 0,
                            "output": 0,
                            "cache_read": 0,
                            "cache_write": 0
                        }
                    }],
                    "deployments": [{
                        "deployment_id": "dep_local",
                        "offering_id": "off_local",
                        "connection_id": "conn_local",
                        "wire_model_id": "local-test",
                        "priority": 1
                    }],
                    "revocation_history": []
                }
            })
        };

        let mapped_ok = resolve(
            &routes,
            &authority_for("http://[::ffff:127.0.0.1]:19981/v1"),
            1,
            "",
            Some("local-test"),
            None,
            None,
            RoutePolicy::FreeLocal,
            "text",
        )
        .await;
        assert!(
            mapped_ok.is_ok(),
            "expected ::ffff:127.0.0.1 accepted, got {mapped_ok:?}"
        );

        for rejected in [
            "http://[::ffff:1.1.1.1]:19981/v1",
            "http://[::ffff:10.0.0.1]:19981/v1",
        ] {
            let res = resolve(
                &routes,
                &authority_for(rejected),
                1,
                "",
                Some("local-test"),
                None,
                None,
                RoutePolicy::FreeLocal,
                "text",
            )
            .await;
            assert!(res.is_err(), "expected {rejected} rejected");
        }
    }
}
