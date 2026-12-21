use super::*;
use crate::engine::provider_routing::{seal_secret, ResolvedProviderRoute};
use crate::engine::provider_wire::WireEndpointTarget;
use crate::engine::serve::bootstrap_turn::mock_storage_tests::{MockReply, MockStorage};
use base64::engine::general_purpose::URL_SAFE;
use base64::Engine as _;
use serde_json::json;
use std::collections::HashMap;
use tofu_resource_fabric::supply::SupplyHealthLedger;

const OWNER: u64 = 7;
const MODEL: &str = "gpt-5.6-luna";

fn key_bytes() -> Vec<u8> {
    URL_SAFE.encode([0x42u8; 32]).into_bytes()
}

fn seal(plaintext: &str, record_id: &str) -> String {
    seal_secret(
        plaintext,
        OWNER,
        record_id,
        &key_bytes(),
        [7u8; 16],
        1_800_000_000,
    )
    .unwrap()
}

fn oauth_token_json(access: &str, account_id: &str) -> String {
    json!({
        "provider": "codex",
        "access_token": access,
        "refresh_token": "refresh",
        "account_id": account_id,
        "expire": 2_100_000_000.0,
    })
    .to_string()
}

struct Fixture {
    // Dropped before `mock`: the cached store holds a client connection the
    // mock server thread must observe closing before it can join.
    routing_store: Arc<CachedModelRoutingStore<Arc<StorageV2Client>>>,
    mock: MockStorage,
}

impl Fixture {
    fn ctx(&self) -> &ServeContext {
        self.mock.ctx()
    }
}

fn start_fixture(tag: &str, authority: Value, secrets: HashMap<String, String>) -> Fixture {
    let mock = MockStorage::start(tag, move |req, _idx| match req.operation.as_str() {
        "model_routing.get" => MockReply::Ok(authority.clone()),
        "model_routing.secret.get" => {
            let reference = req
                .payload
                .get("secret_reference")
                .and_then(Value::as_str)
                .unwrap_or("");
            match secrets.get(reference) {
                Some(ciphertext) => MockReply::Ok(json!({"ciphertext": ciphertext})),
                None => MockReply::Ok(Value::Null),
            }
        }
        other => panic!("unexpected storage operation: {other}"),
    });
    let ctx = mock.ctx();
    std::fs::write(
        ctx.data_root.join("config").join(".secret_encryption.key"),
        key_bytes(),
    )
    .expect("write test secret key");
    let routing_store = Arc::new(CachedModelRoutingStore::new(Arc::clone(&ctx.client)));
    Fixture {
        routing_store,
        mock,
    }
}

fn oauth_only_authority() -> Value {
    json!({
        "revision": 1,
        "document": {
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [{"creator_id": "openai", "name": "OpenAI"}],
            "models": [{
                "creator_id": "openai",
                "model_id": MODEL,
                "display_name": "Luna",
                "capabilities": ["text"],
                "context_window": 128000,
                "registration_state": "ready"
            }],
            "providers": [
                {"provider_id": "oauth_codex", "name": "ChatGPT (Codex subscription)", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-codex", "provider_id": "oauth_codex", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {
                    "connection_id": "conn_codex",
                    "provider_access_id": "pa-codex",
                    "base_url": "https://chatgpt.com/backend-api/codex",
                    "protocol": "openai_responses",
                    "enabled": true,
                    "priority": 10,
                    "extra_headers": {}
                }
            ],
            "credentials": [
                {
                    "credential_id": "cred_codex",
                    "provider_access_id": "pa-codex",
                    "kind": "oauth",
                    "enabled": true,
                    "secret_reference": "sec-codex",
                    "authorization": {
                        "connection_ids": ["conn_codex"],
                        "models": [{"creator_id": "openai", "model_id": MODEL}]
                    }
                }
            ],
            "offerings": [
                {
                    "offering_id": "off-codex-luna",
                    "provider_access_id": "pa-codex",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "openai", "model_id": MODEL},
                    "capabilities": ["text"],
                    "context_window": 128000,
                    "enabled": true,
                    "stale": false,
                    "priority": 10
                }
            ],
            "deployments": [
                {
                    "deployment_id": "dep-codex-luna",
                    "offering_id": "off-codex-luna",
                    "connection_id": "conn_codex",
                    "wire_model_id": MODEL,
                    "identity_confidence": "high",
                    "probe_status": "passed"
                }
            ],
            "revocation_history": []
        }
    })
}

fn mixed_authority() -> Value {
    let mut authority = oauth_only_authority();
    let doc = authority["document"].as_object_mut().unwrap();
    doc["providers"].as_array_mut().unwrap().push(json!({
        "provider_id": "openai", "name": "OpenAI API", "scope": "owner"
    }));
    doc["provider_accesses"].as_array_mut().unwrap().push(json!({
        "provider_access_id": "pa-openai", "provider_id": "openai", "enabled": true, "quota_policy": {}
    }));
    doc["connections"].as_array_mut().unwrap().push(json!({
        "connection_id": "conn_openai",
        "provider_access_id": "pa-openai",
        "base_url": "https://api.openai.com/v1",
        "protocol": "openai_chat",
        "enabled": true,
        "priority": 20,
        "extra_headers": {}
    }));
    doc["credentials"].as_array_mut().unwrap().push(json!({
        "credential_id": "cred_openai",
        "provider_access_id": "pa-openai",
        "kind": "api_key",
        "enabled": true,
        "secret_reference": "sec-openai",
        "authorization": {
            "connection_ids": ["conn_openai"],
            "models": [{"creator_id": "openai", "model_id": MODEL}]
        }
    }));
    doc["offerings"].as_array_mut().unwrap().push(json!({
        "offering_id": "off-openai-luna",
        "provider_access_id": "pa-openai",
        "identity_state": "confirmed",
        "model": {"creator_id": "openai", "model_id": MODEL},
        "capabilities": ["text"],
        "context_window": 128000,
        "enabled": true,
        "stale": false,
        "priority": 20
    }));
    doc["deployments"].as_array_mut().unwrap().push(json!({
        "deployment_id": "dep-openai-luna",
        "offering_id": "off-openai-luna",
        "connection_id": "conn_openai",
        "wire_model_id": MODEL,
        "identity_confidence": "high",
        "probe_status": "passed"
    }));
    authority
}

fn multi_account_authority() -> Value {
    let mut authority = oauth_only_authority();
    let doc = authority["document"].as_object_mut().unwrap();
    doc["credentials"][0]["secret_reference"] = json!("sec-primary");
    doc.insert(
        "subscription_accounts".into(),
        json!([
            {
                "account_id": "oa_aaa",
                "provider": "codex",
                "method": "browser",
                "alias": "Account A",
                "is_default": true,
                "secret_reference": "sec-account-a"
            },
            {
                "account_id": "oa_bbb",
                "provider": "codex",
                "method": "browser",
                "alias": "Account B",
                "is_default": false,
                "secret_reference": "sec-account-b"
            }
        ]),
    );
    authority
}

fn empty_scope_authority() -> Value {
    json!({
        "revision": 1,
        "document": {
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [{"creator_id": "local", "name": "Local"}],
            "models": [{
                "creator_id": "local",
                "model_id": "empty-scope-model",
                "display_name": "Local",
                "capabilities": ["text"],
                "context_window": 4096,
                "registration_state": "ready"
            }],
            "providers": [{"provider_id": "local", "name": "Local", "scope": "local"}],
            "provider_accesses": [
                {"provider_access_id": "pa-local", "provider_id": "local", "enabled": true}
            ],
            "connections": [
                {
                    "connection_id": "conn-local",
                    "provider_access_id": "pa-local",
                    "base_url": "http://127.0.0.1:18001/v1",
                    "protocol": "local_serve",
                    "enabled": true,
                    "priority": 1,
                    "extra_headers": {}
                }
            ],
            "credentials": [
                {
                    "credential_id": "",
                    "provider_access_id": "pa-local",
                    "kind": "local_identity",
                    "enabled": true,
                    "secret_reference": "",
                    "authorization": {
                        "connection_ids": ["conn-local"],
                        "models": [{"creator_id": "local", "model_id": "empty-scope-model"}]
                    }
                }
            ],
            "offerings": [
                {
                    "offering_id": "off-local",
                    "provider_access_id": "pa-local",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "local", "model_id": "empty-scope-model"},
                    "capabilities": ["text"],
                    "context_window": 4096,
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
                }
            ],
            "deployments": [
                {
                    "deployment_id": "dep-local",
                    "offering_id": "off-local",
                    "connection_id": "conn-local",
                    "wire_model_id": "empty-scope-model",
                    "identity_confidence": "high",
                    "probe_status": "passed"
                }
            ],
            "revocation_history": []
        }
    })
}

fn oauth_secrets() -> HashMap<String, String> {
    HashMap::from([(
        "sec-codex".to_owned(),
        seal(&oauth_token_json("oauth-access", "acct-codex"), "sec-codex"),
    )])
}

fn record_scope_cooldown(ctx: &ServeContext, owner: u64, provider: &str, cred: &str, acct: &str) {
    let target = WireEndpointTarget {
        provider_id: provider.to_owned(),
        credential_id: cred.to_owned(),
        account_id: acct.to_owned(),
        ..Default::default()
    };
    let _ = ctx.circuit_breaker.record_quota_exhausted(
        owner,
        &target,
        Some(ctx.circuit_breaker.now_ms().saturating_add(60_000)),
        "insufficient_quota",
        None,
    );
}

fn resolve_routes(
    ctx: &ServeContext,
    routing_store: &Arc<CachedModelRoutingStore<Arc<StorageV2Client>>>,
    config: &Map<String, Value>,
    conversation_id: &str,
    model: &str,
) -> Vec<ResolvedProviderRoute> {
    let lookup =
        native_candidate_lookup(ctx, config, conversation_id, model).expect("candidate lookup");
    native_routes_resolver(ctx, routing_store)
        .resolve_all(&lookup)
        .expect("routes resolve")
}

#[test]
fn oauth_only_route_uses_oauth_manager_and_canonical_scope_cooldown() {
    let fx = start_fixture("cooled-oauth-only", oauth_only_authority(), oauth_secrets());
    let ctx = fx.ctx();
    let config = Map::new();
    assert!(
        !native_model_all_routes_cooled(ctx, &fx.routing_store, &config, "conv-1", MODEL),
        "healthy OAuth-only route must not be treated as cooled"
    );
    record_scope_cooldown(ctx, OWNER, "oauth_codex", "cred_codex", "acct-codex");
    assert!(
        native_model_all_routes_cooled(ctx, &fx.routing_store, &config, "conv-1", MODEL),
        "cooled OAuth-only route must be filtered (requires oauth_manager + canonical scope key)"
    );
    // The turn-scoped cache must serve every candidate lookup from one storage read.
    assert_eq!(
        fx.mock.calls("model_routing.get").len(),
        1,
        "candidate filtering must reuse the cached model-routing authority"
    );
}

#[test]
fn mixed_oauth_and_api_key_route_is_not_misjudged_when_one_source_is_cooled() {
    let secrets = HashMap::from([
        (
            "sec-codex".to_owned(),
            seal(&oauth_token_json("oauth-access", "acct-codex"), "sec-codex"),
        ),
        (
            "sec-openai".to_owned(),
            seal("sk-openai-test-key-123456", "sec-openai"),
        ),
    ]);
    let fx = start_fixture("cooled-mixed", mixed_authority(), secrets);
    let ctx = fx.ctx();
    let config = Map::new();
    let routes = resolve_routes(ctx, &fx.routing_store, &config, "conv-1", MODEL);
    let mut providers: Vec<&str> = routes.iter().map(|r| r.provider_id.as_str()).collect();
    providers.sort_unstable();
    assert_eq!(
        providers,
        vec!["oauth_codex", "openai"],
        "mixed model must resolve both OAuth and api-key routes"
    );
    // Cool only the api-key route: the healthy OAuth sibling must keep the model available.
    record_scope_cooldown(ctx, OWNER, "openai", "cred_openai", "");
    assert!(
        !native_model_all_routes_cooled(ctx, &fx.routing_store, &config, "conv-1", MODEL),
        "cooling the api-key route must not mark the mixed model cooled while OAuth is healthy"
    );
    assert!(!routes_all_cooled_by_credential_scope(
        &routes,
        &ctx.circuit_breaker,
        OWNER
    ));
    // Cool the OAuth sibling too: now every resolved route scope is cooled.
    record_scope_cooldown(ctx, OWNER, "oauth_codex", "cred_codex", "acct-codex");
    assert!(routes_all_cooled_by_credential_scope(
        &routes,
        &ctx.circuit_breaker,
        OWNER
    ));
    assert!(native_model_all_routes_cooled(
        ctx,
        &fx.routing_store,
        &config,
        "conv-1",
        MODEL
    ));
}

#[test]
fn multi_account_oauth_one_cooled_account_does_not_block_healthy_sibling() {
    let secrets = HashMap::from([
        (
            "sec-primary".to_owned(),
            seal(
                &oauth_token_json("oauth-primary", "acct-codex"),
                "sec-primary",
            ),
        ),
        (
            "sec-account-a".to_owned(),
            seal(&oauth_token_json("oauth-a", "acct-a"), "sec-account-a"),
        ),
        (
            "sec-account-b".to_owned(),
            seal(&oauth_token_json("oauth-b", "acct-b"), "sec-account-b"),
        ),
    ]);
    let fx = start_fixture("cooled-multi-account", multi_account_authority(), secrets);
    let ctx = fx.ctx();
    let config = Map::new();
    let routes = resolve_routes(ctx, &fx.routing_store, &config, "conv-1", MODEL);
    let mut accounts: Vec<&str> = routes.iter().map(|r| r.account_id.as_str()).collect();
    accounts.sort_unstable();
    assert_eq!(
        accounts,
        vec!["oa_aaa", "oa_bbb"],
        "subscription_accounts must expand into one route per account"
    );
    assert!(routes
        .iter()
        .all(|r| r.provider_id == "oauth_codex" && r.credential_id == "cred_codex"));
    record_scope_cooldown(ctx, OWNER, "oauth_codex", "cred_codex", "oa_aaa");
    assert!(!routes_all_cooled_by_credential_scope(
        &routes,
        &ctx.circuit_breaker,
        OWNER
    ));
    assert!(
        !native_model_all_routes_cooled(ctx, &fx.routing_store, &config, "conv-1", MODEL),
        "one cooled account must not mark a multi-account model cooled"
    );
    record_scope_cooldown(ctx, OWNER, "oauth_codex", "cred_codex", "oa_bbb");
    assert!(routes_all_cooled_by_credential_scope(
        &routes,
        &ctx.circuit_breaker,
        OWNER
    ));
    assert!(native_model_all_routes_cooled(
        ctx,
        &fx.routing_store,
        &config,
        "conv-1",
        MODEL
    ));
}

#[test]
fn cooldown_is_owner_scoped_and_resolver_err_fails_open() {
    let fx = start_fixture(
        "cooled-owner-scope",
        oauth_only_authority(),
        oauth_secrets(),
    );
    let ctx = fx.ctx();
    let config = Map::new();
    let routes = resolve_routes(ctx, &fx.routing_store, &config, "conv-1", MODEL);
    record_scope_cooldown(ctx, 0, "oauth_codex", "cred_codex", "acct-codex");
    record_scope_cooldown(ctx, OWNER + 1, "oauth_codex", "cred_codex", "acct-codex");
    assert!(
        !routes_all_cooled_by_credential_scope(&routes, &ctx.circuit_breaker, OWNER),
        "another owner's cooldown must not cool this owner's routes"
    );
    assert!(
        !native_model_all_routes_cooled(ctx, &fx.routing_store, &config, "conv-1", MODEL),
        "another owner's cooldown must not block this owner's fallback"
    );
    assert!(
        routes_all_cooled_by_credential_scope(&routes, &ctx.circuit_breaker, OWNER + 1),
        "the other owner's own cooldown must apply to that owner"
    );
    record_scope_cooldown(ctx, OWNER, "oauth_codex", "cred_codex", "acct-codex");
    assert!(
        native_model_all_routes_cooled(ctx, &fx.routing_store, &config, "conv-1", MODEL),
        "own-owner cooldown must apply"
    );

    // Unresolvable storage routes fail open even while the owner has a valid cooldown.
    let mock = MockStorage::start("cooled-storage-err", |req, _idx| {
        match req.operation.as_str() {
            "model_routing.get" => MockReply::Err("database_forbidden", "denied"),
            other => panic!("unexpected storage operation: {other}"),
        }
    });
    let err_ctx = mock.ctx();
    let routing_store = Arc::new(CachedModelRoutingStore::new(Arc::clone(&err_ctx.client)));
    record_scope_cooldown(err_ctx, OWNER, "oauth_codex", "cred_codex", "acct-codex");
    assert!(
        !native_model_all_routes_cooled(err_ctx, &routing_store, &Map::new(), "conv-1", MODEL),
        "resolver Err must fail open instead of blocking the candidate"
    );
}

#[test]
fn empty_credential_scope_fails_open_after_a_real_cooldown_exists() {
    let fx = start_fixture(
        "cooled-empty-scope",
        empty_scope_authority(),
        HashMap::new(),
    );
    let ctx = fx.ctx();
    let config = Map::new();
    let routes = resolve_routes(
        ctx,
        &fx.routing_store,
        &config,
        "conv-1",
        "empty-scope-model",
    );
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].provider_id, "local");
    assert_eq!(routes[0].credential_id, "");
    assert_eq!(routes[0].account_id, "");
    let empty_scope_key = SupplyHealthLedger::credential_supply_id(&routes[0].provider_id, "", "");
    ctx.circuit_breaker.hydrate_quota_exhausted_for_owner(
        OWNER,
        &empty_scope_key,
        ctx.circuit_breaker.now_ms().saturating_add(60_000),
        "test_cooldown",
    );
    assert!(
        !ctx.circuit_breaker
            .active_credential_cooldowns_for_owner(OWNER)
            .is_empty(),
        "fixture must record a live cooldown so the empty-scope guard is exercised"
    );
    assert!(
        !routes_all_cooled_by_credential_scope(&routes, &ctx.circuit_breaker, OWNER),
        "a route with empty credential and account scope must fail open"
    );
    assert!(!native_model_all_routes_cooled(
        ctx,
        &fx.routing_store,
        &config,
        "conv-1",
        "empty-scope-model"
    ));
}

#[test]
fn candidate_lookup_carries_tenant_and_route_pins() {
    let authority = json!({"revision": 1, "document": {}});
    let fx = start_fixture("cooled-lookup", authority, HashMap::new());
    let ctx = fx.ctx();
    let config = json!({
        "_turnPrincipalTenantId": "acme",
        "creatorId": "openai",
        "preferredProviderId": "openai",
        "offeringId": "off-openai-luna",
        "deploymentId": "dep-openai-luna"
    })
    .as_object()
    .unwrap()
    .clone();
    let lookup = native_candidate_lookup(ctx, &config, "conv-1", MODEL).expect("lookup");
    assert_eq!(lookup.tenant_id, "acme");
    assert_eq!(lookup.creator_id.as_deref(), Some("openai"));
    assert_eq!(lookup.preferred_provider_id.as_deref(), Some("openai"));
    assert_eq!(lookup.offering_id.as_deref(), Some("off-openai-luna"));
    assert_eq!(lookup.deployment_id.as_deref(), Some("dep-openai-luna"));
}

#[test]
fn external_admission_failover_skips_cooled_candidate_through_real_resolver_and_breaker() {
    let mut authority = mixed_authority();
    let doc = authority["document"].as_object_mut().unwrap();
    doc["models"].as_array_mut().unwrap().push(json!({
        "creator_id": "openai",
        "model_id": "healthy-model",
        "display_name": "Healthy",
        "capabilities": ["text"],
        "context_window": 128000,
        "registration_state": "ready"
    }));
    // oauth-only model is authorized only on the OAuth credential.
    doc["credentials"][0]["authorization"]["models"] = json!([
        {"creator_id": "openai", "model_id": MODEL}
    ]);
    doc["credentials"][1]["authorization"]["models"] = json!([
        {"creator_id": "openai", "model_id": "healthy-model"}
    ]);
    doc["offerings"].as_array_mut().unwrap().push(json!({
        "offering_id": "off-openai-healthy",
        "provider_access_id": "pa-openai",
        "identity_state": "confirmed",
        "model": {"creator_id": "openai", "model_id": "healthy-model"},
        "capabilities": ["text"],
        "context_window": 128000,
        "enabled": true,
        "stale": false,
        "priority": 30
    }));
    doc["deployments"].as_array_mut().unwrap().push(json!({
        "deployment_id": "dep-openai-healthy",
        "offering_id": "off-openai-healthy",
        "connection_id": "conn_openai",
        "wire_model_id": "healthy-model",
        "identity_confidence": "high",
        "probe_status": "passed"
    }));
    let secrets = HashMap::from([
        (
            "sec-codex".to_owned(),
            seal(&oauth_token_json("oauth-access", "acct-codex"), "sec-codex"),
        ),
        (
            "sec-openai".to_owned(),
            seal("sk-openai-test-key-123456", "sec-openai"),
        ),
    ]);
    let fx = start_fixture("cooled-failover", authority, secrets);
    let ctx = fx.ctx();
    let config = json!({
        "model": "opencode/minimax-m2.5-free",
        "nativeFallbackModel": MODEL,
        "nativeFallbackModels": [MODEL, "healthy-model"],
        "externalRuntime": {"runtime": "opencode_acp", "subscription": "opencode"}
    })
    .as_object()
    .unwrap()
    .clone();
    record_scope_cooldown(ctx, OWNER, "oauth_codex", "cred_codex", "acct-codex");
    let outcome = external_runtime_admission_failover(&config, false, |m| {
        !native_model_all_routes_cooled(ctx, &fx.routing_store, &config, "conv-1", m)
    });
    let ExternalAdmissionFailover::ContinueNative { model, trail } = outcome else {
        panic!("expected ContinueNative, got {outcome:?}");
    };
    assert_eq!(
        model, "healthy-model",
        "resolver-backed cooling check must skip the cooled OAuth-only candidate"
    );
    assert!(trail
        .iter()
        .any(|entry| entry["code"] == json!("external_runtime_admission_required")));
}
