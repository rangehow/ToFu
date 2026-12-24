//! Smart routing, multi-subscription overflow/fallback, model listing (v2 + flat),
//! and per-API-key real usage accounting for `/v1/*` compatibility routes.

use crate::auth::AuthContext;
use crate::rate_limit::ApiKeyRateLimiter;
use crate::routes::http_client::{
    resolve_owner_provider_target, resolve_secret_plaintext, ResolvedProviderTarget,
};
use crate::routes::oauth_live_quota::{resolve_claude_bearer, resolve_codex_bearer};
use crate::routes::{
    hydrate_health_table_from_ledger, load_owner_supply_health, new_route_health_table, now_millis,
    persist_owner_supply_quota_exhausted, tenant_id_str, update_json_file_atomic, NativeRoutes,
};
use chrono::Utc;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use tofu_model_routing::capability_rank::{load_cached_aa_snapshot, CapabilityGoal};
use tofu_model_routing::domain::{NativeModelSelection, ProviderOfferingRef};
use tofu_model_routing::health::{
    classify_failure, is_quota_exhausted_http_error, target_for_failure, HealthTarget,
};
use tofu_model_routing::native_route::{
    capability_routes_for_authority_with_intelligence, native_route_finalize, native_route_prepare,
};
use tofu_model_routing::rate_limit::{
    parse_upstream_response_meta, resolve_exact_reset_at_ms, unwrap_provider_error_message,
};
use tofu_model_routing::selection::CompiledAuthority;
use tofu_model_routing::traversal::{
    compile_candidates, compile_fallbacks_with_intelligence,
    diversify_fallback_candidates_with_intelligence, CompileOptions,
};

#[derive(Clone, Debug)]
pub(super) struct CompatCandidate {
    pub target: ResolvedProviderTarget,
    pub owner_id: i64,
    pub tenant_id: String,
    pub provider_id: String,
    pub deployment_id: String,
    pub connection_id: String,
    pub credential_id: String,
    pub subscription_account_id: String,
}

impl CompatCandidate {
    pub(super) fn health_target(&self, status_code: Option<i64>, kind: &str) -> HealthTarget {
        target_for_failure(
            &self.provider_id,
            &self.deployment_id,
            &self.connection_id,
            &self.credential_id,
            &self.subscription_account_id,
            status_code,
            kind,
        )
    }
}

/// Extract OpenAI `/v1/models` entries from either a v2 `tofu.model-routing/v2`
/// document or a legacy flat document.
pub(super) fn extract_v1_models(row: &Map<String, Value>) -> Vec<Value> {
    let Some(doc) = row.get("document").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut models = Vec::new();
    let mut seen = HashSet::new();

    // Build provider_access_id -> (provider_id, enabled) lookup for v2 docs.
    let mut access_map: BTreeMap<&str, (&str, bool)> = BTreeMap::new();
    if let Some(accesses) = doc.get("provider_accesses").and_then(Value::as_array) {
        for pa in accesses.iter().filter_map(Value::as_object) {
            let id = pa
                .get("id")
                .or_else(|| pa.get("provider_access_id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let provider = pa.get("provider_id").and_then(Value::as_str).unwrap_or(id);
            let enabled = pa.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            if !id.is_empty() {
                access_map.insert(id, (provider, enabled));
            }
        }
    }

    if let Some(offerings) = doc.get("offerings").and_then(Value::as_array) {
        for item in offerings.iter().filter_map(Value::as_object) {
            if item.get("enabled").and_then(Value::as_bool) == Some(false)
                || item.get("stale").and_then(Value::as_bool) == Some(true)
            {
                continue;
            }
            // Check v2 provider_access enabled state if referenced.
            let pa_id = item
                .get("provider_access_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            if let Some((_, enabled)) = access_map.get(pa_id) {
                if !enabled {
                    continue;
                }
            }
            // v2 nested model ref: `offering.model.{creator_id, model_id}`
            let nested_model = item.get("model").and_then(Value::as_object);
            let id = nested_model
                .and_then(|m| m.get("model_id").and_then(Value::as_str))
                .or_else(|| item.get("model_id").and_then(Value::as_str))
                .or_else(|| item.get("wire_model_id").and_then(Value::as_str))
                .or_else(|| item.get("wire_model").and_then(Value::as_str))
                .unwrap_or("");
            let owned_by = nested_model
                .and_then(|m| m.get("creator_id").and_then(Value::as_str))
                .or_else(|| access_map.get(pa_id).map(|(p, _)| *p))
                .or_else(|| item.get("provider_id").and_then(Value::as_str))
                .unwrap_or("tofu");
            if !id.is_empty() && seen.insert(id.to_owned()) {
                models.push(json!({
                    "id": id,
                    "object": "model",
                    "created": 0,
                    "owned_by": owned_by,
                }));
            }
        }
    }
    models
}

/// Abstract auto-routing model aliases that explicitly delegate model choice
/// to the routing authority (permitting cross-model fallback).
pub(super) fn is_abstract_model_alias(model: &str) -> bool {
    matches!(
        model.trim().to_ascii_lowercase().as_str(),
        "auto" | "default"
    )
}

/// Whether `/v1/*` routing may append cross-model fallback candidates via
/// `compile_fallbacks`.
///
/// Explicit concrete model requests (e.g., `deepseek-v4.1-flash`) MUST stay
/// strictly same-model (multi-channel / multi-account / multi-credential
/// failover via `compile_candidates` only) unless the caller explicitly opts
/// into cross-model fallback or selects an abstract alias / auto-routing.
pub(super) fn should_compile_cross_model_fallbacks(
    requested_model: Option<&str>,
    explicit_allow_cross_model_fallback: bool,
) -> bool {
    if explicit_allow_cross_model_fallback {
        return true;
    }
    match requested_model.map(str::trim).filter(|s| !s.is_empty()) {
        None => true,
        Some(m) => is_abstract_model_alias(m),
    }
}

/// Resolve an ordered failover candidate list using `tofu-model-routing`
/// (with HealthTable ranking, multi-subscription overflow, and opt-in fallback
/// compilation), gracefully falling back to legacy flat route resolution for
/// non-v2 fixture documents.
#[allow(clippy::too_many_arguments)]
pub(super) async fn resolve_compat_candidates(
    routes: &NativeRoutes,
    ctx: &AuthContext,
    owner_id: i64,
    requested_model: Option<&str>,
    creator_id: Option<&str>,
    preferred_provider: Option<&str>,
    allow_cross_model_fallback: bool,
    capability: &str,
) -> Result<Vec<CompatCandidate>, String> {
    let tenant = tenant_id_str(Some(ctx));
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant.clone()));

    let row_val = routes
        .query("model_routing.get", payload)
        .await
        .map_err(|e| format!("Failed to read model routing configuration: {}", e.message))?;

    let revision = row_val["revision"].as_i64().unwrap_or(0);
    let doc = row_val.get("document").cloned().unwrap_or(Value::Null);
    let is_v2 = doc.get("schema").and_then(Value::as_str) == Some("tofu.model-routing/v2")
        || doc.get("contract_version").and_then(Value::as_str) == Some("tofu.model-routing/v2")
        || doc.get("provider_accesses").is_some();

    if is_v2 {
        let has_v2_deployments = doc
            .get("deployments")
            .and_then(Value::as_array)
            .is_some_and(|d| !d.is_empty());
        if has_v2_deployments {
            if let Ok(authority) = CompiledAuthority::from_normalized(doc.clone()) {
                let protocols: Vec<String> = if capability == "embedding" {
                    vec!["openai".into(), "openai_chat".into(), "local".into()]
                } else {
                    vec![
                        "openai".into(),
                        "openai_chat".into(),
                        "openai_responses".into(),
                        "anthropic".into(),
                        "anthropic_messages".into(),
                        "local".into(),
                        "local_serve".into(),
                    ]
                };
                let cap = if capability == "embedding" {
                    "embedding"
                } else {
                    "text"
                };
                let now_ms = u64::try_from(now_millis()).unwrap_or(0);
                let now = (now_ms as f64) / 1000.0;
                let options = CompileOptions {
                    required_capabilities: vec![cap.into()],
                    required_protocols: protocols.clone(),
                    required_context: 1,
                    now,
                    health_now: Some(now),
                    ..CompileOptions::default()
                };

                let req_model_trimmed = requested_model.map(str::trim).filter(|s| !s.is_empty());
                let creator_trimmed = creator_id.map(str::trim).unwrap_or("");
                let pref_provider_trimmed = preferred_provider.map(str::trim).unwrap_or("");
                let is_explicit_concrete_model =
                    req_model_trimmed.is_some_and(|m| !is_abstract_model_alias(m));
                let permit_cross_model = should_compile_cross_model_fallbacks(
                    req_model_trimmed,
                    allow_cross_model_fallback,
                );

                let aa_snapshot = load_cached_aa_snapshot(&routes.config_dir(), now);
                let primary_selection = if let Some(m) =
                    req_model_trimmed.filter(|m| !is_abstract_model_alias(m))
                {
                    authority
                        .resolve_compatible_model(m, creator_trimmed, pref_provider_trimmed)
                        .ok()
                } else {
                    // Abstract alias (`auto` / `default`) or omitted model: try literal match
                    // first (only if a custom offering literally named that exists), then
                    // auto-route by capability.
                    req_model_trimmed
                        .and_then(|m| {
                            authority
                                .resolve_compatible_model(m, creator_trimmed, pref_provider_trimmed)
                                .ok()
                        })
                        .or_else(|| {
                            capability_routes_for_authority_with_intelligence(
                                &authority,
                                cap,
                                &protocols,
                                now,
                                aa_snapshot.as_deref(),
                            )
                            .ok()
                            .and_then(|choices| {
                                choices.into_iter().find_map(|choice| {
                                    let pid = choice["provider_id"].as_str()?;
                                    let oid = choice["offering_id"].as_str()?;
                                    Some(NativeModelSelection {
                                        model: None,
                                        provider_offering: Some(ProviderOfferingRef {
                                            provider_id: pid.to_owned(),
                                            offering_id: oid.to_owned(),
                                        }),
                                        preferred_provider_id: if !pref_provider_trimmed.is_empty()
                                        {
                                            pref_provider_trimmed.to_owned()
                                        } else {
                                            pid.to_owned()
                                        },
                                    })
                                })
                            })
                        })
                };

                if let Some(selection) = primary_selection {
                    let ledger = load_owner_supply_health(routes, owner_id).await;
                    let mut compiled_list = {
                        let mut health = routes.route_health_for_owner_with_ledger(
                            owner_id, &tenant, &ledger, now_ms, now,
                        );
                        let mut list =
                            compile_candidates(&authority, &selection, &options, Some(&mut health))
                                .map(|t| t.candidates)
                                .unwrap_or_default();
                        if list.is_empty() && !permit_cross_model {
                            // When every same-model route is in temporary health cooldown and
                            // cross-model fallback is disallowed, still surface transiently
                            // cooled same-model candidates (rather than hard-failing with 503)
                            // while continuing to exclude durably exhausted credentials from
                            // the owner's `SupplyHealthLedger` until their exact reset time.
                            let mut durable_health = new_route_health_table();
                            hydrate_health_table_from_ledger(
                                &mut durable_health,
                                &ledger,
                                now_ms,
                                now,
                            );
                            list = compile_candidates(
                                &authority,
                                &selection,
                                &options,
                                Some(&mut durable_health),
                            )
                            .map(|t| t.candidates)
                            .unwrap_or_default();
                        }
                        if permit_cross_model {
                            let orig_provider = list
                                .first()
                                .map(|c| c.score.provider_id.clone())
                                .unwrap_or_else(|| pref_provider_trimmed.to_owned());
                            if let Ok(fallbacks) = compile_fallbacks_with_intelligence(
                                &authority,
                                &selection,
                                &options,
                                Some(&mut health),
                                &orig_provider,
                                &[],
                                aa_snapshot.as_deref(),
                            ) {
                                // Deprioritize the primary candidate's provider and
                                // interleave remaining healthy providers round-robin
                                // inside capability tiers so frontier models always
                                // precede dominated/superseded legacy models.
                                let diversified = diversify_fallback_candidates_with_intelligence(
                                    fallbacks,
                                    &orig_provider,
                                    CapabilityGoal::QualityFirst,
                                    aa_snapshot.as_deref(),
                                    now,
                                );
                                for fb in diversified {
                                    if !list.iter().any(|existing| {
                                        existing.score.deployment_id == fb.score.deployment_id
                                            && existing.score.credential_id
                                                == fb.score.credential_id
                                            && existing.subscription_account_id
                                                == fb.subscription_account_id
                                    }) {
                                        list.push(fb);
                                    }
                                }
                            }
                        }
                        list
                    };

                    let mut resolved = Vec::new();
                    for cand in compiled_list.drain(..) {
                        let cand_provider_id = cand.score.provider_id.clone();
                        let cand_deployment_id = cand.score.deployment_id.clone();
                        let cand_credential_id = cand.score.credential_id.clone();
                        let cand_connection_id = cand
                            .connection
                            .get("connection_id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let cand_model_id = cand
                            .model
                            .as_ref()
                            .and_then(|m| m.get("model_id"))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let cand_wire_model = cand
                            .deployment
                            .get("wire_model_id")
                            .and_then(Value::as_str)
                            .unwrap_or(&cand_model_id)
                            .to_owned();
                        let cand_json = cand.to_json();
                        let Ok(prepared) = native_route_prepare(
                            std::slice::from_ref(&cand_json),
                            owner_id,
                            &tenant,
                            revision,
                            true,
                            None,
                        ) else {
                            continue;
                        };
                        let reference = prepared["secret_reference"].as_str().unwrap_or_default();
                        let oauth_provider = cand_json["credential"]["oauth_provider"]
                            .as_str()
                            .or_else(|| prepared["metadata"]["oauth_provider"].as_str())
                            .unwrap_or_default();
                        let cred_kind =
                            cand_json["credential"]["kind"].as_str().unwrap_or_default();
                        let is_oauth_codex = cred_kind == "oauth"
                            && (oauth_provider.eq_ignore_ascii_case("codex")
                                || cand_provider_id.contains("codex"));
                        let is_oauth_claude = cred_kind == "oauth"
                            && (oauth_provider.eq_ignore_ascii_case("claude")
                                || cand_provider_id.contains("claude_oauth"));
                        let secret = if !reference.is_empty() {
                            resolve_secret_plaintext(
                                routes.route_store(),
                                &routes.config_dir(),
                                owner_id,
                                &tenant,
                                reference,
                            )
                            .await
                        } else {
                            None
                        };
                        let oauth_codex_bearer = if is_oauth_codex {
                            resolve_codex_bearer(routes, owner_id, ctx, doc.as_object()).await
                        } else {
                            None
                        };
                        let oauth_claude_bearer = if is_oauth_claude {
                            resolve_claude_bearer(routes, owner_id, ctx, doc.as_object()).await
                        } else {
                            None
                        };
                        if is_oauth_codex
                            && oauth_codex_bearer
                                .as_ref()
                                .is_none_or(|b| b.access_token.trim().is_empty())
                        {
                            continue;
                        }
                        if is_oauth_claude
                            && oauth_claude_bearer
                                .as_ref()
                                .is_none_or(|b| b.access_token.trim().is_empty())
                        {
                            continue;
                        }
                        if cred_kind != "local_identity"
                            && !is_oauth_codex
                            && !is_oauth_claude
                            && secret.as_deref().unwrap_or("").is_empty()
                        {
                            continue;
                        }
                        let Some(config) = prepared["metadata"].as_object() else {
                            continue;
                        };
                        let Some(headers) = prepared["headers"].as_object() else {
                            continue;
                        };
                        let Ok(binding) = native_route_finalize(
                            &cand_json,
                            prepared["base_url"].as_str().unwrap_or_default(),
                            headers,
                            config,
                            secret.as_deref(),
                            owner_id,
                            &tenant,
                            revision,
                            &[],
                            false,
                            None,
                        ) else {
                            continue;
                        };
                        let metadata = &binding["metadata"];
                        let private = &binding["private"];
                        let protocol = metadata["protocol"].as_str().unwrap_or("openai");
                        let base_url = private["endpoint"]
                            .as_str()
                            .or_else(|| prepared["base_url"].as_str())
                            .unwrap_or_default()
                            .to_owned();
                        if base_url.is_empty() {
                            continue;
                        }
                        let mut extra_headers: Vec<(String, String)> = private["headers"]
                            .as_object()
                            .map(|m| {
                                m.iter()
                                    .filter(|(name, _)| {
                                        !name.eq_ignore_ascii_case("content-type")
                                            && !name.eq_ignore_ascii_case("accept")
                                    })
                                    .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                                    .collect()
                            })
                            .unwrap_or_default();
                        let mut api_key = String::new();
                        if let Some(bearer) = oauth_codex_bearer {
                            let existing_map: Map<String, Value> = extra_headers
                                .iter()
                                .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                                .collect();
                            let acct_id = bearer
                                .chatgpt_account_id
                                .as_deref()
                                .map(str::trim)
                                .unwrap_or("");
                            let (client_version, user_agent) =
                                tofu_oauth::cloaking::resolve_codex_client_identity_from_env();
                            let wire_model_for_hdr =
                                metadata["wire_model"].as_str().unwrap_or(&cand_wire_model);
                            let codex_map = tofu_oauth::cloaking::build_codex_headers(
                                &existing_map,
                                wire_model_for_hdr,
                                &client_version,
                                &user_agent,
                                None,
                                acct_id,
                                "",
                            );
                            extra_headers = codex_map
                                .into_iter()
                                .filter(|(name, _)| {
                                    !name.eq_ignore_ascii_case("content-type")
                                        && !name.eq_ignore_ascii_case("accept")
                                        && !name.eq_ignore_ascii_case("authorization")
                                })
                                .filter_map(|(k, v)| Some((k, v.as_str()?.to_owned())))
                                .collect();
                            extra_headers.push((
                                "Authorization".to_owned(),
                                format!("Bearer {}", bearer.access_token),
                            ));
                            api_key = bearer.access_token;
                        } else if let Some(bearer) = oauth_claude_bearer {
                            extra_headers
                                .retain(|(name, _)| !name.eq_ignore_ascii_case("authorization"));
                            extra_headers.push((
                                "Authorization".to_owned(),
                                format!("Bearer {}", bearer.access_token),
                            ));
                            api_key = bearer.access_token;
                        }
                        resolved.push(CompatCandidate {
                            target: ResolvedProviderTarget {
                                model_id: metadata["logical_model"]
                                    .as_str()
                                    .unwrap_or(&cand_model_id)
                                    .to_owned(),
                                wire_model: metadata["wire_model"]
                                    .as_str()
                                    .unwrap_or(&cand_wire_model)
                                    .to_owned(),
                                provider_id: cand_provider_id.clone(),
                                base_url,
                                protocol: protocol.to_owned(),
                                api_key,
                                extra_headers,
                                paid_chat: None,
                            },
                            owner_id,
                            tenant_id: tenant.clone(),
                            provider_id: cand_provider_id,
                            deployment_id: cand_deployment_id,
                            connection_id: cand_connection_id,
                            credential_id: cand_credential_id,
                            subscription_account_id: cand.subscription_account_id,
                        });
                    }
                    if !resolved.is_empty() {
                        return Ok(resolved);
                    }
                }
                if is_explicit_concrete_model && !permit_cross_model {
                    if let Some(m) = req_model_trimmed {
                        return Err(format!("No available route for requested model '{m}'"));
                    }
                }
            }
        }
    }

    // Legacy flat document fallback (used by older fixtures and simplified configs).
    let target = resolve_owner_provider_target(
        routes,
        owner_id,
        &tenant,
        requested_model,
        preferred_provider,
        capability,
    )
    .await?;
    Ok(vec![CompatCandidate {
        owner_id,
        tenant_id: tenant,
        provider_id: target.provider_id.clone(),
        deployment_id: target.wire_model.clone(),
        connection_id: target.base_url.clone(),
        credential_id: String::new(),
        subscription_account_id: String::new(),
        target,
    }])
}

/// Classify an upstream HTTP failure status + error body into the canonical
/// health failure kind using the shared `tofu_model_routing::health` authority
/// so quota/balance/plan-exhausted 429/402/403 responses cool down the entire
/// credential/subscription account instead of only a single deployment.
pub(super) fn classify_http_failure_kind(status_code: u16, detail: &str) -> &'static str {
    if tofu_model_routing::resilience::is_quota_exhausted_any_status(Some(status_code), detail)
        || is_quota_exhausted_http_error(status_code, detail)
    {
        "insufficient_quota"
    } else if status_code == 429 {
        "ratelimit"
    } else {
        "upstream_http_error"
    }
}

/// Stable credential/account scope key for skipping sibling models on a source
/// that just returned quota exhaustion within the same `/v1/*` request loop.
pub(super) fn quota_scope_key(cand: &CompatCandidate) -> Option<String> {
    if !cand.subscription_account_id.is_empty() {
        Some(format!(
            "acct:{}:{}",
            cand.provider_id, cand.subscription_account_id
        ))
    } else if !cand.credential_id.is_empty() {
        Some(format!("cred:{}:{}", cand.provider_id, cand.credential_id))
    } else {
        None
    }
}

pub(super) fn record_candidate_failure(
    routes: &NativeRoutes,
    cand: &CompatCandidate,
    status_code: Option<i64>,
    kind: &str,
    headers: &[(&str, &str)],
    raw_body: &str,
) {
    let now_ms = now_millis();
    let now_u64 = u64::try_from(now_ms).unwrap_or(0);
    let now_s = (now_ms as f64) / 1000.0;
    let (retry_after_secs, response_meta) =
        parse_upstream_response_meta(headers.iter().copied(), now_u64);
    let parse_body = kind == "insufficient_quota" || matches!(status_code, Some(402 | 429 | 529));
    let body_for_reset = if parse_body { raw_body } else { "" };
    let exact_reset_ms = resolve_exact_reset_at_ms(None, &response_meta, body_for_reset, now_u64);
    let cooldown_seconds = exact_reset_ms
        .map(|reset_ms| (reset_ms.saturating_sub(now_u64) as f64) / 1000.0)
        .or_else(|| retry_after_secs.filter(|&s| s > 0).map(|s| s as f64));
    let target = cand.health_target(status_code, kind);
    let reason = classify_failure(status_code, kind);
    routes.record_route_failure(
        &cand.tenant_id,
        cand.owner_id,
        target,
        reason,
        cooldown_seconds,
        now_s,
    );
    // Feed the unified SupplyHealthAuthority + cross-process tofu-engine so
    // `/v1/*` compat traffic and main Chat Turns share one live health truth.
    if cand.owner_id > 0 {
        let route_id = tofu_model_routing::resilience::RouteIdentity {
            provider_id: cand.provider_id.clone(),
            connection_id: cand.connection_id.clone(),
            deployment_id: cand.deployment_id.clone(),
            credential_id: cand.credential_id.clone(),
            account_id: cand.subscription_account_id.clone(),
            logical_model_id: cand.target.wire_model.clone(),
            wire_model_id: cand.target.wire_model.clone(),
            routing_revision: 0,
            external_runtime: None,
            is_codex_chatgpt_account: cand.provider_id == "oauth_codex",
        };
        let owned_headers: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        let verdict = tofu_model_routing::resilience::classify_supply_signal(
            &tofu_model_routing::resilience::RawFailureSignal {
                source: tofu_model_routing::resilience::ObservationSource::LiveHttp,
                http_status: status_code.and_then(|s| u16::try_from(s).ok()),
                headers: &owned_headers,
                error_code: (!kind.is_empty()).then_some(kind),
                body_or_detail: raw_body,
                route: &route_id,
                now_ms: now_u64,
                oauth_refresh_exhausted: false,
            },
        );
        if verdict.class.marks_supply_unhealthy() {
            routes.push_supply_health_observation(
                cand.owner_id,
                &cand.tenant_id,
                tofu_model_routing::resilience::SupplyObservation::Failure {
                    scope: verdict.scope,
                    class: verdict.class,
                    horizon: verdict.horizon,
                    source: tofu_model_routing::resilience::ObservationSource::LiveHttp,
                    upstream_code: verdict.upstream_code,
                    detail: (!verdict.detail.is_empty()).then_some(verdict.detail),
                    persist_durable: verdict.persist_durable,
                    observed_at_ms: now_u64,
                },
            );
        }
    }
    if kind == "insufficient_quota"
        && cand.owner_id > 0
        && !cand.provider_id.trim().is_empty()
        && (!cand.credential_id.trim().is_empty()
            || !cand.subscription_account_id.trim().is_empty())
    {
        let supply_id = tofu_resource_fabric::supply::SupplyHealthLedger::credential_supply_id(
            &cand.provider_id,
            &cand.credential_id,
            &cand.subscription_account_id,
        );
        let exact_reset_at_ms = exact_reset_ms.and_then(|ms| i64::try_from(ms).ok());
        let detail = unwrap_provider_error_message(raw_body).unwrap_or_else(|| {
            let trimmed = raw_body.trim();
            if trimmed.is_empty() {
                "insufficient_quota".to_owned()
            } else {
                trimmed.to_owned()
            }
        });
        let store = routes.store_arc();
        let owner_id = cand.owner_id;
        crate::spawn_task(async move {
            persist_owner_supply_quota_exhausted(
                &store,
                owner_id,
                &supply_id,
                &detail,
                exact_reset_at_ms,
                now_ms,
            )
            .await;
        });
    }
}

pub(super) fn record_candidate_success(routes: &NativeRoutes, cand: &CompatCandidate) {
    routes.record_route_success(
        &cand.tenant_id,
        cand.owner_id,
        &cand.provider_id,
        &cand.deployment_id,
        &cand.connection_id,
        &cand.credential_id,
        &cand.subscription_account_id,
    );
    if cand.owner_id > 0 {
        let now_u64 = u64::try_from(now_millis()).unwrap_or(0);
        let route_id = tofu_model_routing::resilience::RouteIdentity {
            provider_id: cand.provider_id.clone(),
            connection_id: cand.connection_id.clone(),
            deployment_id: cand.deployment_id.clone(),
            credential_id: cand.credential_id.clone(),
            account_id: cand.subscription_account_id.clone(),
            logical_model_id: cand.target.wire_model.clone(),
            wire_model_id: cand.target.wire_model.clone(),
            routing_revision: 0,
            external_runtime: None,
            is_codex_chatgpt_account: cand.provider_id == "oauth_codex",
        };
        for scope in
            tofu_model_routing::resilience::SupplyHealthAuthority::scopes_for_route(&route_id)
        {
            routes.push_supply_health_observation(
                cand.owner_id,
                &cand.tenant_id,
                tofu_model_routing::resilience::SupplyObservation::Success {
                    scope,
                    observed_at_ms: now_u64,
                },
            );
        }
    }
}

/// Persist real request/token usage into `<config_dir>/usage.json` (read by
/// `GET /api/v4/usage`) and update the in-process TPD rate limiter.
pub(super) fn record_api_key_usage(
    config_dir: PathBuf,
    rate_limiter: Arc<ApiKeyRateLimiter>,
    key_id: String,
    provider_id: String,
    model_id: String,
    sample: crate::routes::usage::ApiKeyUsageSample,
) {
    if key_id.is_empty() {
        return;
    }
    let total_tokens = sample.total_tokens;
    if total_tokens > 0 {
        rate_limiter.record_tokens(&key_id, total_tokens);
    }

    // Structured accounting log (no prompt/content). Enables hit-rate localization by provider/model.
    let hit_ratio = match (sample.cache_read_tokens, sample.uncached_input_tokens) {
        (Some(cr), Some(unc)) => {
            let denom = cr.saturating_add(unc);
            if denom > 0 {
                Some((cr as f64) / (denom as f64))
            } else {
                None
            }
        }
        _ => None,
    };
    eprintln!(
        "[compat_llm][usage] provider={} model={} input_tokens={} output_tokens={} cache_read_tokens={} cache_write_tokens={} uncached_input_tokens={} total_tokens={} hit_ratio={}",
        if provider_id.is_empty() { "-" } else { provider_id.as_str() },
        if model_id.is_empty() { "-" } else { model_id.as_str() },
        sample
            .input_tokens
            .map(|v| v.to_string())
            .unwrap_or_else(|| "unknown".to_owned()),
        sample
            .output_tokens
            .map(|v| v.to_string())
            .unwrap_or_else(|| "unknown".to_owned()),
        sample
            .cache_read_tokens
            .map(|v| v.to_string())
            .unwrap_or_else(|| "unknown".to_owned()),
        sample
            .cache_write_tokens
            .map(|v| v.to_string())
            .unwrap_or_else(|| "unknown".to_owned()),
        sample
            .uncached_input_tokens
            .map(|v| v.to_string())
            .unwrap_or_else(|| "unknown".to_owned()),
        total_tokens,
        hit_ratio
            .map(|v| format!("{v:.6}"))
            .unwrap_or_else(|| "unknown".to_owned()),
    );

    if tofu_core_utils::llm_audit::configured_logs_dir().is_some() {
        let _ = tofu_core_utils::llm_audit::record(tofu_core_utils::llm_audit::LlmAuditRecord {
            process: "tofu-server".to_owned(),
            caller: "compat_llm_api".to_owned(),
            selection_reason: "api_key_request".to_owned(),
            credential_id: key_id.clone(),
            provider_id: provider_id.clone(),
            logical_model: model_id.clone(),
            wire_model: model_id.clone(),
            status: "ok".to_owned(),
            http_status: Some(200),
            input_tokens: sample.input_tokens.unwrap_or(0).max(0) as u64,
            output_tokens: sample.output_tokens.unwrap_or(0).max(0) as u64,
            cache_read_tokens: sample.cache_read_tokens.unwrap_or(0).max(0) as u64,
            cache_write_tokens: sample.cache_write_tokens.unwrap_or(0).max(0) as u64,
            total_tokens,
            ..Default::default()
        });
    }

    let day = Utc::now().format("%Y-%m-%d").to_string();
    let usage_path = config_dir.join("usage.json");
    let breakdown = sample.to_breakdown();
    crate::spawn_blocking(move || {
        if let Err(err) = update_json_file_atomic(
            &usage_path,
            json!({ "days": {} }),
            false,
            |mut current| -> Result<(Option<Value>, ()), ()> {
                if !current.is_object() {
                    current = json!({ "days": {} });
                }
                let Some(root) = current.as_object_mut() else {
                    return Err(());
                };
                let days = root
                    .entry("days".to_owned())
                    .or_insert_with(|| Value::Object(Map::new()));
                if !days.is_object() {
                    *days = Value::Object(Map::new());
                }
                let Some(days_obj) = days.as_object_mut() else {
                    return Err(());
                };
                let day_map = days_obj
                    .entry(day.clone())
                    .or_insert_with(|| Value::Object(Map::new()));
                if !day_map.is_object() {
                    *day_map = Value::Object(Map::new());
                }
                let Some(day_obj) = day_map.as_object_mut() else {
                    return Err(());
                };
                let key_entry = day_obj
                    .entry(key_id.clone())
                    .or_insert_with(|| json!({ "requests": 0, "tokens": 0, "by_model": {} }));
                if let Some(obj) = key_entry.as_object_mut() {
                    let reqs = obj.get("requests").and_then(Value::as_u64).unwrap_or(0);
                    let toks = obj.get("tokens").and_then(Value::as_u64).unwrap_or(0);
                    obj.insert("requests".into(), Value::from(reqs.saturating_add(1)));
                    obj.insert(
                        "tokens".into(),
                        Value::from(toks.saturating_add(total_tokens)),
                    );
                    // Aggregate optional breakdown fields (missing = unknown, never synthesize 0).
                    fn add_opt(obj: &mut Map<String, Value>, key: &str, delta: Option<i64>) {
                        if let Some(d) = delta {
                            let prev = obj.get(key).and_then(Value::as_i64).unwrap_or(0);
                            obj.insert(key.to_owned(), Value::from(prev.saturating_add(d)));
                        }
                    }
                    add_opt(obj, "input_tokens", breakdown.input_tokens);
                    add_opt(obj, "output_tokens", breakdown.output_tokens);
                    add_opt(obj, "cache_read_tokens", breakdown.cache_read_tokens);
                    add_opt(obj, "cache_write_tokens", breakdown.cache_write_tokens);
                    add_opt(
                        obj,
                        "uncached_input_tokens",
                        breakdown.uncached_input_tokens,
                    );

                    if !model_id.is_empty() {
                        let by_model = obj
                            .entry("by_model".to_owned())
                            .or_insert_with(|| Value::Object(Map::new()));
                        if let Some(bm) = by_model.as_object_mut() {
                            let prev = bm
                                .get(&model_id)
                                .and_then(|v| match v {
                                    Value::Number(_) => v.as_u64(),
                                    Value::Object(m) => m.get("tokens").and_then(Value::as_u64),
                                    _ => None,
                                })
                                .unwrap_or(0);
                            let mut model_obj = match bm.get(&model_id) {
                                Some(Value::Object(m)) => m.clone(),
                                _ => Map::new(),
                            };
                            model_obj.insert(
                                "tokens".to_owned(),
                                Value::from(prev.saturating_add(total_tokens.max(1))),
                            );
                            add_opt(&mut model_obj, "input_tokens", breakdown.input_tokens);
                            add_opt(&mut model_obj, "output_tokens", breakdown.output_tokens);
                            add_opt(
                                &mut model_obj,
                                "cache_read_tokens",
                                breakdown.cache_read_tokens,
                            );
                            add_opt(
                                &mut model_obj,
                                "cache_write_tokens",
                                breakdown.cache_write_tokens,
                            );
                            add_opt(
                                &mut model_obj,
                                "uncached_input_tokens",
                                breakdown.uncached_input_tokens,
                            );
                            bm.insert(model_id.clone(), Value::Object(model_obj));
                        }
                    }
                }
                Ok((Some(current), ()))
            },
        ) {
            eprintln!(
                "[compat_llm] failed to persist API key usage receipt ({}): {err:?}",
                usage_path.display()
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_concrete_model_disables_cross_model_fallback_by_default() {
        assert!(!should_compile_cross_model_fallbacks(
            Some("deepseek-v4.1-flash"),
            false
        ));
        assert!(!should_compile_cross_model_fallbacks(
            Some("claude-opus-4-7"),
            false
        ));
        assert!(!should_compile_cross_model_fallbacks(
            Some("gpt-5.6"),
            false
        ));
    }

    #[test]
    fn abstract_aliases_omitted_model_and_explicit_opt_in_allow_cross_model_fallback() {
        assert!(should_compile_cross_model_fallbacks(None, false));
        assert!(should_compile_cross_model_fallbacks(Some(""), false));
        assert!(should_compile_cross_model_fallbacks(Some("auto"), false));
        assert!(should_compile_cross_model_fallbacks(Some("AUTO"), false));
        assert!(should_compile_cross_model_fallbacks(Some("default"), false));
        assert!(should_compile_cross_model_fallbacks(
            Some("deepseek-v4.1-flash"),
            true
        ));
    }

    #[tokio::test]
    async fn record_api_key_usage_writes_cache_breakdown_and_preserves_legacy_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let config_dir = tmp.path().to_path_buf();
        let usage_path = config_dir.join("usage.json");
        std::fs::create_dir_all(&config_dir).unwrap();
        // Legacy row (no breakdown fields) must remain readable/mergeable.
        std::fs::write(
            &usage_path,
            serde_json::to_string(&json!({
                "days": {
                    "2099-01-01": {
                        "key-1": { "requests": 1, "tokens": 10, "by_model": { "m1": 10 } }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let limiter = Arc::new(ApiKeyRateLimiter::default());
        let sample = crate::routes::usage::ApiKeyUsageSample {
            total_tokens: 300,
            input_tokens: Some(200),
            output_tokens: Some(100),
            cache_read_tokens: Some(120),
            cache_write_tokens: Some(30),
            uncached_input_tokens: Some(80),
        };
        record_api_key_usage(
            config_dir.clone(),
            Arc::clone(&limiter),
            "key-1".to_owned(),
            "openai".to_owned(),
            "gpt-5.4".to_owned(),
            sample,
        );
        // wait for the spawn_blocking writer to persist today's row
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let mut written = Value::Null;
        for _ in 0..500 {
            if let Ok(text) = std::fs::read_to_string(&usage_path) {
                if let Ok(parsed) = serde_json::from_str::<Value>(&text) {
                    if parsed["days"]
                        .get(&today)
                        .and_then(|d| d.get("key-1"))
                        .is_some()
                    {
                        written = parsed;
                        break;
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let days = written["days"].as_object().unwrap();
        assert!(
            days.get(&today).is_some(),
            "usage writer did not persist {today} within test wait"
        );
        // Legacy day preserved.
        let legacy = &days["2099-01-01"]["key-1"];
        assert_eq!(legacy["requests"], 1);
        assert_eq!(legacy["tokens"], 10);
        assert!(
            legacy.get("cache_read_tokens").is_none(),
            "legacy row must not get fake zero"
        );

        // New day written with breakdown.
        let row = &days[&today]["key-1"];
        assert_eq!(row["requests"], 1);
        assert_eq!(row["tokens"], 300);
        assert_eq!(row["input_tokens"], 200);
        assert_eq!(row["output_tokens"], 100);
        assert_eq!(row["cache_read_tokens"], 120);
        assert_eq!(row["cache_write_tokens"], 30);
        assert_eq!(row["uncached_input_tokens"], 80);
        let model = &row["by_model"]["gpt-5.4"];
        assert_eq!(model["tokens"], 300);
        assert_eq!(model["cache_read_tokens"], 120);
        assert_eq!(model["uncached_input_tokens"], 80);
        // hit ratio computable
        let cr = row["cache_read_tokens"].as_i64().unwrap() as f64;
        let unc = row["uncached_input_tokens"].as_i64().unwrap() as f64;
        let hit_ratio = cr / (cr + unc);
        assert!((hit_ratio - 0.6).abs() < 1e-9);
    }

    #[test]
    fn classify_http_failure_kind_distinguishes_quota_from_transient_ratelimit() {
        assert_eq!(
            classify_http_failure_kind(429, r#"{"error":{"code":"insufficient_quota"}}"#),
            "insufficient_quota"
        );
        assert_eq!(
            classify_http_failure_kind(402, "Payment Required"),
            "insufficient_quota"
        );
        assert_eq!(
            classify_http_failure_kind(429, "Rate limit reached: too many requests per minute"),
            "ratelimit"
        );
        assert_eq!(
            classify_http_failure_kind(529, "overloaded"),
            "upstream_http_error"
        );
    }

    struct RoutingTestStore {
        doc: Value,
        records: std::sync::Mutex<std::collections::HashMap<(String, String), Value>>,
    }

    impl crate::routes::ApiStoragePort for RoutingTestStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            match operation {
                "model_routing.get" => Ok(json!({ "document": self.doc, "revision": 1 })),
                "record.get" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let key = payload
                        .get("key")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let guard = self.records.lock().unwrap();
                    if let Some(val) = guard.get(&(ns.clone(), key.clone())) {
                        return Ok(
                            json!({ "namespace": ns, "key": key, "value": val, "version": 1 }),
                        );
                    }
                    Ok(Value::Null)
                }
                _ => Ok(Value::Null),
            }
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

    fn dual_local_doc() -> Value {
        json!({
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
                { "connection_id": "conn_a", "provider_access_id": "acc_a", "base_url": "http://127.0.0.1:19991/v1", "protocol": "openai", "enabled": true, "priority": 1 },
                { "connection_id": "conn_b", "provider_access_id": "acc_b", "base_url": "http://127.0.0.1:19992/v1", "protocol": "openai", "enabled": true, "priority": 2 }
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
        })
    }

    fn owner_ctx(owner_id: i64, tenant_id: Option<&str>) -> AuthContext {
        AuthContext {
            key_id: format!("k-{owner_id}"),
            name: format!("u-{owner_id}"),
            scopes: std::collections::BTreeSet::from(["chat".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner_id),
            account_user_id: String::new(),
            tenant_id: tenant_id.map(str::to_owned),
        }
    }

    #[tokio::test]
    async fn resolve_compat_candidates_isolates_owners_and_respects_durable_exhaustion_on_retry() {
        use tofu_resource_fabric::supply::{SupplyHealthLedger, SUPPLY_HEALTH_NAMESPACE};

        let now_ms = crate::routes::now_millis();
        let mut ledger = SupplyHealthLedger::default();
        // Multi-day reset (3 days out, well past 300s).
        ledger.record_quota_exhausted_until(
            SupplyHealthLedger::credential_supply_id("prov_a", "cred_a", ""),
            "monthly quota exhausted",
            Some(now_ms + 3 * 86_400_000),
            now_ms,
        );
        let mut records = std::collections::HashMap::new();
        records.insert(
            (
                SUPPLY_HEALTH_NAMESPACE.to_owned(),
                SupplyHealthLedger::storage_key(1),
            ),
            serde_json::to_value(&ledger).unwrap(),
        );
        let store = Arc::new(RoutingTestStore {
            doc: dual_local_doc(),
            records: std::sync::Mutex::new(records),
        });
        let routes = NativeRoutes::with_store(store.clone());

        // 1. Owner 1 skips durably exhausted cred_a and selects cred_b;
        //    owner 2 (and owner 1 in no-ledger) still sees cred_a first.
        let cands_1 = resolve_compat_candidates(
            &routes,
            &owner_ctx(1, Some("t1")),
            1,
            Some("gpt-test"),
            None,
            None,
            false,
            "text",
        )
        .await
        .expect("owner 1 resolves backup");
        let ids_1: Vec<&str> = cands_1.iter().map(|c| c.credential_id.as_str()).collect();
        assert_eq!(
            ids_1,
            vec!["cred_b"],
            "durably exhausted cred_a leaked: {ids_1:?}"
        );

        let cands_2 = resolve_compat_candidates(
            &routes,
            &owner_ctx(2, Some("t1")),
            2,
            Some("gpt-test"),
            None,
            None,
            false,
            "text",
        )
        .await
        .expect("owner 2 resolves primary");
        assert_eq!(cands_2[0].credential_id, "cred_a");

        // 2. When owner 1's backup cred_b is ALSO transiently cooled, same-model retry
        //    only surfaces transiently cooled cred_b and STILL excludes durably exhausted cred_a.
        record_candidate_failure(
            &routes,
            &cands_1[0],
            Some(529),
            "upstream_http_error",
            &[],
            "",
        );
        let retry_1 = resolve_compat_candidates(
            &routes,
            &owner_ctx(1, Some("t1")),
            1,
            Some("gpt-test"),
            None,
            None,
            false,
            "text",
        )
        .await
        .expect("transiently cooled cred_b still surfaced");
        let retry_ids: Vec<&str> = retry_1.iter().map(|c| c.credential_id.as_str()).collect();
        assert_eq!(
            retry_ids,
            vec!["cred_b"],
            "same-model retry must not resurrect durably exhausted cred_a: {retry_ids:?}"
        );

        // 3. Transient failure recorded for owner 1 in tenant t1 does not bleed into owner 2 or tenant t2.
        let cands_2_after = resolve_compat_candidates(
            &routes,
            &owner_ctx(2, Some("t1")),
            2,
            Some("gpt-test"),
            None,
            None,
            false,
            "text",
        )
        .await
        .expect("owner 2 unaffected");
        let ids_2_after: Vec<&str> = cands_2_after
            .iter()
            .map(|c| c.credential_id.as_str())
            .collect();
        assert_eq!(ids_2_after, vec!["cred_a", "cred_b"]);

        // 4. When ALL same-model credentials are durably exhausted, retry returns Err.
        ledger.record_quota_exhausted_until(
            SupplyHealthLedger::credential_supply_id("prov_b", "cred_b", ""),
            "monthly quota exhausted",
            Some(now_ms + 3 * 86_400_000),
            now_ms,
        );
        store.records.lock().unwrap().insert(
            (
                SUPPLY_HEALTH_NAMESPACE.to_owned(),
                SupplyHealthLedger::storage_key(1),
            ),
            serde_json::to_value(&ledger).unwrap(),
        );
        let err = resolve_compat_candidates(
            &routes,
            &owner_ctx(1, Some("t1")),
            1,
            Some("gpt-test"),
            None,
            None,
            false,
            "text",
        )
        .await
        .unwrap_err();
        assert!(err.contains("gpt-test"), "unexpected err: {err}");
    }
}
