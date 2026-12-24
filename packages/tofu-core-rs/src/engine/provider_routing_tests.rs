use super::*;
use std::sync::Mutex;

pub(super) struct MockModelRoutingStore {
    authority: Mutex<Option<Value>>,
    secrets: Mutex<HashMap<String, String>>,
    expected_owner: u64,
}

impl MockModelRoutingStore {
    pub(super) fn new(owner: u64, authority: Option<Value>, secrets: Vec<(&str, String)>) -> Self {
        Self {
            authority: Mutex::new(authority),
            secrets: Mutex::new(
                secrets
                    .into_iter()
                    .map(|(k, v)| (k.to_owned(), v))
                    .collect(),
            ),
            expected_owner: owner,
        }
    }
}

impl ModelRoutingStore for MockModelRoutingStore {
    fn get_authority(
        &self,
        owner_user_id: u64,
        _tenant_id: &str,
    ) -> Result<Option<Value>, RouteResolveError> {
        if owner_user_id != self.expected_owner {
            return Err(RouteResolveError::new(
                RouteResolveErrorKind::OwnerScopeMismatch,
                "owner mismatch",
            ));
        }
        Ok(self.authority.lock().unwrap().clone())
    }

    fn get_secret(
        &self,
        owner_user_id: u64,
        _tenant_id: &str,
        secret_reference: &str,
    ) -> Result<Option<String>, RouteResolveError> {
        if owner_user_id != self.expected_owner {
            return Err(RouteResolveError::new(
                RouteResolveErrorKind::OwnerScopeMismatch,
                "owner mismatch",
            ));
        }
        Ok(self.secrets.lock().unwrap().get(secret_reference).cloned())
    }
}

pub(super) fn test_fernet_key() -> Vec<u8> {
    URL_SAFE.encode([0x42u8; 32]).into_bytes()
}

fn sample_authority_for_dialects(revocations: Value, cred_enabled: bool) -> Value {
    json!({
        "revision": 3,
        "document": {
            "contract_version": MODEL_ROUTING_CONTRACT_VERSION,
            "revision": 3,
            "creators": [
                {"creator_id": "openai", "name": "OpenAI"},
                {"creator_id": "anthropic", "name": "Anthropic"},
            ],
            "models": [
                {"creator_id": "openai", "model_id": "gpt-4.1", "display_name": "GPT-4.1", "capabilities": ["text"], "context_window": 128000, "quality_rank": 90.0},
                {"creator_id": "openai", "model_id": "o3", "display_name": "o3", "capabilities": ["text"], "context_window": 200000, "quality_rank": 95.0},
                {"creator_id": "anthropic", "model_id": "claude-sonnet-4", "display_name": "Claude Sonnet 4", "capabilities": ["text"], "context_window": 200000, "quality_rank": 94.0},
            ],
            "providers": [
                {"provider_id": "openai_direct", "name": "OpenAI Direct", "scope": "public"},
                {"provider_id": "anthropic_direct", "name": "Anthropic Direct", "scope": "public"},
            ],
            "provider_accesses": [
                {"provider_access_id": "acc-openai", "provider_id": "openai_direct", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "acc-anthropic", "provider_id": "anthropic_direct", "enabled": true, "quota_policy": {}},
            ],
            "connections": [
                {
                    "connection_id": "conn-chat",
                    "provider_access_id": "acc-openai",
                    "base_url": "https://api.openai.com/v1/",
                    "protocol": "openai",
                    "priority": 10,
                    "enabled": true,
                    "extra_headers": {"X-Conn": "chat-conn", "X-Override": "from-conn"}
                },
                {
                    "connection_id": "conn-responses",
                    "provider_access_id": "acc-openai",
                    "base_url": "https://api.openai.com/v1",
                    "protocol": "openai_responses",
                    "priority": 10,
                    "enabled": true,
                    "extra_headers": {"X-Responses": "1"}
                },
                {
                    "connection_id": "conn-anthropic",
                    "provider_access_id": "acc-anthropic",
                    "base_url": "https://api.anthropic.com",
                    "protocol": "anthropic",
                    "priority": 10,
                    "enabled": true,
                    "extra_headers": {"X-Anthropic-Route": "direct"}
                },
            ],
            "credentials": [
                {
                    "credential_id": "cred-openai",
                    "provider_access_id": "acc-openai",
                    "kind": "api_key",
                    "enabled": cred_enabled,
                    "secret_reference": "sec-openai-1",
                    "authorization": {
                        "connection_ids": ["conn-chat", "conn-responses"],
                        "models": [
                            {"creator_id": "openai", "model_id": "gpt-4.1"},
                            {"creator_id": "openai", "model_id": "o3"},
                        ]
                    },
                    "quota_policy": {}
                },
                {
                    "credential_id": "cred-anthropic",
                    "provider_access_id": "acc-anthropic",
                    "kind": "api_key",
                    "enabled": cred_enabled,
                    "secret_reference": "sec-anthropic-1",
                    "authorization": {
                        "connection_ids": ["conn-anthropic"],
                        "models": [
                            {"creator_id": "anthropic", "model_id": "claude-sonnet-4"},
                        ]
                    },
                    "quota_policy": {}
                },
            ],
            "offerings": [
                {
                    "offering_id": "off-gpt41",
                    "provider_access_id": "acc-openai",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "openai", "model_id": "gpt-4.1"},
                    "capabilities": ["text"],
                    "context_window": 128000,
                    "enabled": true,
                    "stale": false,
                    "priority": 10
                },
                {
                    "offering_id": "off-o3",
                    "provider_access_id": "acc-openai",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "openai", "model_id": "o3"},
                    "capabilities": ["text"],
                    "context_window": 200000,
                    "enabled": true,
                    "stale": false,
                    "priority": 10
                },
                {
                    "offering_id": "off-claude",
                    "provider_access_id": "acc-anthropic",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "anthropic", "model_id": "claude-sonnet-4"},
                    "capabilities": ["text"],
                    "context_window": 200000,
                    "enabled": true,
                    "stale": false,
                    "priority": 10
                },
            ],
            "deployments": [
                {
                    "deployment_id": "dep-gpt41",
                    "offering_id": "off-gpt41",
                    "connection_id": "conn-chat",
                    "wire_model_id": "gpt-4.1-2025-04-14",
                    "priority": 10,
                    "max_output_tokens": 16384,
                    "extra_headers": {"X-Dep": "dep-hdr", "X-Override": "from-dep"},
                    "identity_confidence": "high",
                    "probe_status": "passed"
                },
                {
                    "deployment_id": "dep-o3",
                    "offering_id": "off-o3",
                    "connection_id": "conn-responses",
                    "wire_model_id": "o3-2025-04-16",
                    "priority": 10,
                    "identity_confidence": "high",
                    "probe_status": "passed"
                },
                {
                    "deployment_id": "dep-claude",
                    "offering_id": "off-claude",
                    "connection_id": "conn-anthropic",
                    "wire_model_id": "claude-sonnet-4-20250514",
                    "priority": 10,
                    "identity_confidence": "high",
                    "probe_status": "passed"
                },
            ],
            "revocation_history": revocations,
        }
    })
}

#[test]
fn fernet_roundtrip_and_tamper_rejection() {
    let key = test_fernet_key();
    let ct = fernet_encrypt(&key, b"sk-live-secret-999888777", [7u8; 16], 1_700_000_000)
        .expect("encrypt");
    let pt = fernet_decrypt(&key, &ct).expect("decrypt");
    assert_eq!(pt, b"sk-live-secret-999888777");

    // Tamper one byte of ciphertext -> HMAC check must fail closed.
    let mut tampered = URL_SAFE.decode(ct.as_bytes()).unwrap();
    tampered[26] ^= 0x01;
    let tampered_b64 = URL_SAFE.encode(&tampered);
    assert!(fernet_decrypt(&key, &tampered_b64).is_none());

    // Wrong key -> fail closed.
    let wrong_key = URL_SAFE.encode([0x99u8; 32]).into_bytes();
    assert!(fernet_decrypt(&wrong_key, &ct).is_none());
}

#[test]
fn resolves_openai_chat_responses_and_anthropic_with_headers_and_redaction() {
    let key = test_fernet_key();
    let openai_envelope = json!({
        "format": CREDENTIAL_ENVELOPE_FORMAT,
        "api_key": "sk-openai-secret-1234567890",
        "extra_headers": {"X-Override": "from-secret", "X-Gateway-Token": "gw-tok-secret-987654321"}
    })
    .to_string();
    let ct_openai = seal_secret(&openai_envelope, 7, "sec-openai-1", &key, [1u8; 16], 100).unwrap();
    let ct_anthropic = seal_secret(
        "sk-ant-raw-secret-abcdef12345",
        7,
        "sec-anthropic-1",
        &key,
        [2u8; 16],
        100,
    )
    .unwrap();

    let store = MockModelRoutingStore::new(
        7,
        Some(sample_authority_for_dialects(json!([]), true)),
        vec![
            ("sec-openai-1", ct_openai),
            ("sec-anthropic-1", ct_anthropic),
        ],
    );
    let resolver = StorageProviderResolver::new(store, SecretKeySource::Explicit(key));

    // 1. OpenAI Chat
    let chat = resolver
        .resolve(&RouteLookup::for_model(7, "gpt-4.1"))
        .unwrap();
    assert_eq!(chat.dialect, ProviderDialect::Chat);
    assert_eq!(chat.dialect.to_protocol(), Protocol::OpenAi);
    assert_eq!(chat.base_url, "https://api.openai.com/v1");
    assert_eq!(chat.wire_model_id, "gpt-4.1-2025-04-14");
    assert_eq!(chat.api_key, "sk-openai-secret-1234567890");
    assert_eq!(chat.max_output_tokens, Some(16384));
    assert_eq!(chat.context_window, Some(128_000));
    assert!(chat
        .extra_headers
        .contains(&("X-Conn".into(), "chat-conn".into())));
    assert!(chat
        .extra_headers
        .contains(&("X-Dep".into(), "dep-hdr".into())));
    // Secret header overrides deployment header which overrides connection header.
    assert!(chat
        .extra_headers
        .contains(&("X-Override".into(), "from-secret".into())));
    // Debug format must never leak raw secret!
    let dbg = format!("{chat:?}");
    assert!(!dbg.contains("sk-openai-secret-1234567890"));
    assert!(!dbg.contains("gw-tok-secret-987654321"));

    // Redactor catches both api_key and sensitive extra header!
    let redactor = chat.credential_redactor();
    let redacted =
        redactor.redact("leaked sk-openai-secret-1234567890 and gw-tok-secret-987654321");
    assert!(!redacted.contains("sk-openai-secret-1234567890"));
    assert!(!redacted.contains("gw-tok-secret-987654321"));

    // 2. OpenAI Responses
    let responses = resolver
        .resolve(&RouteLookup::for_model(7, "openai/o3"))
        .unwrap();
    assert_eq!(responses.dialect, ProviderDialect::Responses);
    assert_eq!(responses.dialect.to_protocol(), Protocol::Responses);
    assert_eq!(responses.wire_model_id, "o3-2025-04-16");
    assert_eq!(responses.api_key, "sk-openai-secret-1234567890");

    // 3. Anthropic Messages (raw api_key secret)
    let anthropic = resolver
        .resolve(&RouteLookup::for_model(7, "claude-sonnet-4"))
        .unwrap();
    assert_eq!(anthropic.dialect, ProviderDialect::Anthropic);
    assert_eq!(anthropic.dialect.to_protocol(), Protocol::Anthropic);
    assert_eq!(anthropic.base_url, "https://api.anthropic.com");
    assert_eq!(anthropic.wire_model_id, "claude-sonnet-4-20250514");
    assert_eq!(anthropic.api_key, "sk-ant-raw-secret-abcdef12345");
}

#[test]
fn preserves_each_authorized_offerings_own_context_capacity() {
    let key = test_fernet_key();
    let credential = seal_secret("fixture-key", 7, "sec-openai-1", &key, [1u8; 16], 100).unwrap();
    let mut authority = sample_authority_for_dialects(json!([]), true);
    let document = authority["document"].as_object_mut().unwrap();
    let exact_offering = document["offerings"][0].clone();
    let exact_deployment = document["deployments"][0].clone();
    for (name, capacity) in [("smaller", Some(32_768)), ("unknown", None)] {
        let mut offering = exact_offering.clone();
        offering["offering_id"] = json!(name);
        offering["context_window"] = json!(capacity);
        document
            .get_mut("offerings")
            .unwrap()
            .as_array_mut()
            .unwrap()
            .push(offering);
        let mut deployment = exact_deployment.clone();
        deployment["deployment_id"] = json!(name);
        deployment["offering_id"] = json!(name);
        deployment["wire_model_id"] = json!(format!("gpt-4.1-{name}"));
        document
            .get_mut("deployments")
            .unwrap()
            .as_array_mut()
            .unwrap()
            .push(deployment);
    }
    let resolver = StorageProviderResolver::new(
        MockModelRoutingStore::new(7, Some(authority), vec![("sec-openai-1", credential)]),
        SecretKeySource::Explicit(key),
    );
    let routes = resolver
        .resolve_all(&RouteLookup::for_model(7, "gpt-4.1"))
        .unwrap();
    let capacity = |id| {
        let route = routes.iter().find(|route| route.offering_id == id).unwrap();
        assert_eq!(route.revision, 3);
        route.context_window
    };
    assert_eq!(capacity("off-gpt41"), Some(128_000));
    assert_eq!(capacity("smaller"), Some(32_768));
    assert_eq!(capacity("unknown"), None);
}

#[test]
fn scheduled_summary_requires_exact_free_loopback_quote_and_capacity() {
    let price = json!({
        "currency":"USD", "unit":"per_million_tokens",
        "input":0, "output":0, "cache_read":0, "cache_write":0,
    });
    let resolve = |address: &str, price: Value, context: Value| {
        let authority = json!({
            "revision":1, "document":{
                "revision":1, "contract_version":MODEL_ROUTING_CONTRACT_VERSION,
                "creators":[{"creator_id":"local","name":"Local"}],
                "models":[{"creator_id":"local","model_id":"reply","capabilities":["text"],"context_window":65536}],
                "providers":[{"provider_id":"ollama","scope":"local"}],
                "provider_accesses":[{"provider_access_id":"local","provider_id":"ollama","enabled":true}],
                "connections":[{"connection_id":"loopback","provider_access_id":"local","enabled":true,
                    "base_url":address,"protocol":"local_serve"}],
                "credentials":[{"credential_id":"identity","provider_access_id":"local","kind":"local_identity",
                    "enabled":true,"secret_reference":"","authorization":{"connection_ids":["loopback"],
                        "models":[{"creator_id":"local","model_id":"reply"}]}}],
                "offerings":[{"offering_id":"text","provider_access_id":"local","identity_state":"confirmed",
                    "model":{"creator_id":"local","model_id":"reply"},"capabilities":["text"],"enabled":true,
                    "stale":false,"context_window":context,"actual_pricing":price}],
                "deployments":[{"deployment_id":"wire","offering_id":"text","connection_id":"loopback",
                    "wire_model_id":"reply-wire","max_output_tokens":2048,
                    "identity_confidence":"high","probe_status":"passed"}],
                "revocation_history":[],
            }
        });
        let resolver = StorageProviderResolver::new(
            MockModelRoutingStore::new(7, Some(authority), vec![]),
            SecretKeySource::Explicit(test_fernet_key()),
        );
        resolver
            .resolve(&RouteLookup::for_model(7, "reply"))
            .unwrap()
    };
    let local = "http://127.0.0.1:1234/v1";
    let resolved = resolve(local, price.clone(), json!(16384));
    assert_eq!(resolved.local_zero_price_context(2048), Some(16_384));
    assert_eq!(resolved.local_zero_price_context(2049), None);
    assert_eq!(
        resolve("http://[::1]:1234/v1", price.clone(), json!(16384)).local_zero_price_context(2048),
        Some(16_384),
    );
    assert_eq!(
        resolve(
            "http://[::ffff:127.0.0.1]:1234/v1",
            price.clone(),
            json!(16384)
        )
        .local_zero_price_context(2048),
        Some(16_384),
    );
    for non_loopback in [
        "http://[::ffff:1.1.1.1]:1234/v1",
        "http://[::ffff:10.0.0.1]:1234/v1",
    ] {
        assert_eq!(
            resolve(non_loopback, price.clone(), json!(16384)).local_zero_price_context(2048),
            None,
            "{non_loopback}"
        );
    }
    assert_eq!(
        resolve("http://localhost:1234/v1", price.clone(), json!(16384))
            .local_zero_price_context(2048),
        None,
    );
    assert_eq!(
        resolve(local, price.clone(), Value::Null).local_zero_price_context(2048),
        None,
    );
    let mut paid = price.clone();
    paid["cache_write"] = json!(0.01);
    assert_eq!(
        resolve(local, paid, json!(16384)).local_zero_price_context(2048),
        None
    );
    let mut incomplete = price;
    incomplete.as_object_mut().unwrap().remove("cache_write");
    assert_eq!(
        resolve(local, incomplete, json!(16384)).local_zero_price_context(2048),
        None
    );
}

#[test]
fn fails_closed_on_missing_revoked_disabled_or_wrong_owner_credentials() {
    let key = test_fernet_key();

    // Missing secret in storage -> CredentialSecretMissing
    let store_missing = MockModelRoutingStore::new(
        7,
        Some(sample_authority_for_dialects(json!([]), true)),
        vec![],
    );
    let resolver =
        StorageProviderResolver::new(store_missing, SecretKeySource::Explicit(key.clone()));
    let err = resolver
        .resolve(&RouteLookup::for_model(7, "gpt-4.1"))
        .unwrap_err();
    assert_eq!(err.kind, RouteResolveErrorKind::CredentialSecretMissing);

    // Revoked in revocation_history -> CredentialRevoked
    let ct = seal_secret(
        "sk-valid-key-12345678",
        7,
        "sec-openai-1",
        &key,
        [3u8; 16],
        100,
    )
    .unwrap();
    let store_revoked = MockModelRoutingStore::new(
        7,
        Some(sample_authority_for_dialects(
            json!([{
                "credential_id": "cred-openai",
                "creator_id": "openai",
                "model_id": "gpt-4.1",
                "model_revoked": true,
                "excluded_wire_model_ids": []
            }]),
            true,
        )),
        vec![("sec-openai-1", ct.clone())],
    );
    let resolver =
        StorageProviderResolver::new(store_revoked, SecretKeySource::Explicit(key.clone()));
    let err = resolver
        .resolve(&RouteLookup::for_model(7, "gpt-4.1"))
        .unwrap_err();
    assert_eq!(err.kind, RouteResolveErrorKind::CredentialRevoked);

    // Disabled credential -> CredentialRevoked
    let store_disabled = MockModelRoutingStore::new(
        7,
        Some(sample_authority_for_dialects(json!([]), false)),
        vec![("sec-openai-1", ct.clone())],
    );
    let resolver =
        StorageProviderResolver::new(store_disabled, SecretKeySource::Explicit(key.clone()));
    let err = resolver
        .resolve(&RouteLookup::for_model(7, "gpt-4.1"))
        .unwrap_err();
    assert_eq!(err.kind, RouteResolveErrorKind::CredentialRevoked);

    // Secret sealed for owner 9 cannot be opened for owner 7 -> CredentialSecretInvalid
    let ct_wrong_owner = seal_secret(
        "sk-foreign-owner-secret",
        9,
        "sec-openai-1",
        &key,
        [4u8; 16],
        100,
    )
    .unwrap();
    let store_wrong_owner = MockModelRoutingStore::new(
        7,
        Some(sample_authority_for_dialects(json!([]), true)),
        vec![("sec-openai-1", ct_wrong_owner)],
    );
    let resolver = StorageProviderResolver::new(store_wrong_owner, SecretKeySource::Explicit(key));
    let err = resolver
        .resolve(&RouteLookup::for_model(7, "gpt-4.1"))
        .unwrap_err();
    assert_eq!(err.kind, RouteResolveErrorKind::CredentialSecretInvalid);
}

#[test]
fn inference_profile_merges_model_offering_connection_and_deployment() {
    let model = json!({
        "creator_id": "deepseek",
        "model_id": "deepseek-v4.1-flash-1017",
        "inference_profile": {
            "reasoning": {
                "support": "supported",
                "wire_format": "thinking_type",
                "can_disable": true,
                "default_effort": "high",
                "supported_efforts": ["low", "high", "max"]
            },
            "source": "official"
        }
    });
    let model_map = model.as_object().unwrap();

    // 1. Offering with empty `{}` must inherit model's reasoning profile rather than returning `{}`.
    let empty_offering = json!({"inference_profile": {}});
    let plain_conn = json!({"protocol": "openai"});
    let plain_dep = json!({});
    let inherited = resolve_candidate_inference_profile(
        Some(model_map),
        empty_offering.as_object().unwrap(),
        plain_conn.as_object().unwrap(),
        plain_dep.as_object().unwrap(),
    )
    .expect("model profile must be inherited");
    assert_eq!(inherited["reasoning"]["support"], "supported");
    assert_eq!(inherited["reasoning"]["wire_format"], "thinking_type");

    // 2. Connection with only `features` must NOT wipe out offering's `reasoning`.
    let opencode_offering = json!({
        "inference_profile": {
            "reasoning": {
                "support": "supported",
                "wire_format": "reasoning_effort",
                "can_disable": false,
                "default_effort": "high",
                "supported_efforts": ["low", "high", "max"]
            },
            "source": "configured"
        }
    });
    let opencode_conn = json!({
        "protocol": "openai",
        "inference_profile": {
            "features": {"cache_affinity_opencode_session": "supported"},
            "source": "configured"
        }
    });
    let merged = resolve_candidate_inference_profile(
        Some(model_map),
        opencode_offering.as_object().unwrap(),
        opencode_conn.as_object().unwrap(),
        plain_dep.as_object().unwrap(),
    )
    .expect("offering reasoning + connection features must merge");
    assert_eq!(merged["reasoning"]["support"], "supported");
    assert_eq!(merged["reasoning"]["wire_format"], "reasoning_effort");
    assert_eq!(merged["reasoning"]["can_disable"], false);
    assert_eq!(
        merged["features"]["cache_affinity_opencode_session"],
        "supported"
    );

    // 3. Empty profiles across all layers yield `None`.
    let empty_model = json!({"inference_profile": {}});
    assert_eq!(
        resolve_candidate_inference_profile(
            Some(empty_model.as_object().unwrap()),
            empty_offering.as_object().unwrap(),
            plain_conn.as_object().unwrap(),
            plain_dep.as_object().unwrap(),
        ),
        None
    );
}

#[test]
fn resolves_slash_prefixed_pending_identity_google_models() {
    let key = test_fernet_key();
    let secret_ct = seal_secret(
        r#"{"format":"tofu.credential-secret/v1","api_key":"google-key-1"}"#,
        7,
        "sec-google",
        &key,
        [0x11u8; 16],
        1_700_000_000,
    )
    .unwrap();
    let doc = json!({
        "contract_version": MODEL_ROUTING_CONTRACT_VERSION,
        "revision": 1,
        "creators": [],
        "revocation_history": [],
        "providers": [{"provider_id": "sub_credit_antigravity", "name": "Antigravity API", "scope": "owner"}],
        "provider_accesses": [{"provider_access_id": "pa_ag", "provider_id": "sub_credit_antigravity", "enabled": true}],
        "connections": [{
            "connection_id": "conn_ag",
            "provider_access_id": "pa_ag",
            "base_url": "https://generativelanguage.googleapis.com/v1beta/openai",
            "protocol": "openai_chat",
            "enabled": true,
            "priority": 100
        }],
        "credentials": [{
            "credential_id": "cred_ag",
            "provider_access_id": "pa_ag",
            "kind": "api_key",
            "secret_reference": "sec-google",
            "enabled": true,
            "authorization": {
                "connection_ids": ["conn_ag"],
                "offering_ids": ["off_ag_pending"]
            }
        }],
        "offerings": [{
            "offering_id": "off_ag_pending",
            "provider_access_id": "pa_ag",
            "identity_state": "pending_identity",
            "pending_model_id": "models/gemini-3-flash-preview",
            "enabled": true,
            "stale": false,
            "priority": 100
        }],
        "deployments": [{
            "deployment_id": "dep_ag_pending",
            "offering_id": "off_ag_pending",
            "connection_id": "conn_ag",
            "wire_model_id": "models/gemini-3-flash-preview",
            "priority": 100
        }],
        "models": []
    });
    let store = MockModelRoutingStore::new(
        7,
        Some(json!({"revision": 1, "document": doc})),
        vec![("sec-google", secret_ct)],
    );
    let resolver = StorageProviderResolver::new(store, SecretKeySource::Explicit(key));
    let route = resolver
        .resolve(&RouteLookup::for_model(7, "models/gemini-3-flash-preview"))
        .expect("slash-prefixed pending_identity model must resolve cleanly");
    assert_eq!(route.provider_id, "sub_credit_antigravity");
    assert_eq!(route.wire_model_id, "models/gemini-3-flash-preview");
    assert_eq!(route.dialect, ProviderDialect::Chat);
}

#[test]
fn cached_model_routing_store_deduplicates_authority_and_secret_reads_within_turn() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingStore {
        authority_calls: AtomicUsize,
        secret_calls: AtomicUsize,
    }

    impl ModelRoutingStore for CountingStore {
        fn get_authority(
            &self,
            _owner_user_id: u64,
            _tenant_id: &str,
        ) -> Result<Option<Value>, RouteResolveError> {
            self.authority_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Some(json!({"revision": 3, "document": {"offerings": []}})))
        }

        fn get_secret(
            &self,
            _owner_user_id: u64,
            _tenant_id: &str,
            secret_reference: &str,
        ) -> Result<Option<String>, RouteResolveError> {
            self.secret_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Some(format!("ct:{secret_reference}")))
        }
    }

    let inner = Arc::new(CountingStore {
        authority_calls: AtomicUsize::new(0),
        secret_calls: AtomicUsize::new(0),
    });
    struct ArcStore(Arc<CountingStore>);
    impl ModelRoutingStore for ArcStore {
        fn get_authority(
            &self,
            owner_user_id: u64,
            tenant_id: &str,
        ) -> Result<Option<Value>, RouteResolveError> {
            self.0.get_authority(owner_user_id, tenant_id)
        }

        fn get_secret(
            &self,
            owner_user_id: u64,
            tenant_id: &str,
            secret_reference: &str,
        ) -> Result<Option<String>, RouteResolveError> {
            self.0
                .get_secret(owner_user_id, tenant_id, secret_reference)
        }
    }

    let cached = CachedModelRoutingStore::new(ArcStore(Arc::clone(&inner)));
    assert!(cached.cached_authority(7, "").is_none());
    let a1 = cached.get_authority(7, "").unwrap();
    let a2 = cached.get_authority(7, "").unwrap();
    assert_eq!(a1, a2);
    assert_eq!(cached.cached_authority(7, ""), a1);
    assert_eq!(inner.authority_calls.load(Ordering::SeqCst), 1);

    let s1 = cached.get_secret(7, "", "sec-1").unwrap();
    let s2 = cached.get_secret(7, "", "sec-1").unwrap();
    assert_eq!(s1, s2);
    assert_eq!(inner.secret_calls.load(Ordering::SeqCst), 1);

    // Seeding from Group A's batched `model_routing.get` avoids any inner RPC.
    let seeded_store = CachedModelRoutingStore::new(ArcStore(Arc::clone(&inner)));
    let seeded_doc = json!({"revision": 9, "document": {"offerings": []}});
    seeded_store.seed_authority(7, "t-batch", Some(seeded_doc.clone()));
    assert_eq!(
        seeded_store.get_authority(7, "t-batch").unwrap(),
        Some(seeded_doc)
    );
    assert_eq!(inner.authority_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn normalizes_models_wire_prefix_against_google_canonical_and_wire_id() {
    let lookup = RouteLookup::for_model(7, "models/gemini-3-flash-preview");
    assert_eq!(lookup.creator_id.as_deref(), Some("google"));
    assert_eq!(lookup.model_id, "gemini-3-flash-preview");

    // Non-Google slug keeps creator unset instead of forcing "google".
    let custom = RouteLookup::for_model(7, "models/acme-custom-1");
    assert_eq!(custom.creator_id, None);
    assert_eq!(custom.model_id, "acme-custom-1");

    let key = test_fernet_key();
    let secret_ct = seal_secret(
        "sk-gemini-test-key-1234",
        7,
        "sec-gem",
        &key,
        [0x22u8; 16],
        1_700_000_000,
    )
    .unwrap();
    let doc = json!({
        "contract_version": MODEL_ROUTING_CONTRACT_VERSION,
        "revision": 1,
        "creators": [{"creator_id": "google", "name": "Google"}],
        "models": [{
            "creator_id": "google",
            "model_id": "gemini-3-flash-preview",
            "display_name": "Gemini 3 Flash Preview",
            "capabilities": ["text"],
            "context_window": 1_000_000
        }],
        "revocation_history": [],
        "providers": [{"provider_id": "openrouter", "name": "OpenRouter", "scope": "public"}],
        "provider_accesses": [{"provider_access_id": "pa_or", "provider_id": "openrouter", "enabled": true}],
        "connections": [{
            "connection_id": "conn_or",
            "provider_access_id": "pa_or",
            "base_url": "https://generativelanguage.googleapis.com/v1beta",
            "protocol": "gemini",
            "enabled": true,
            "priority": 100
        }],
        "credentials": [{
            "credential_id": "cred_or",
            "provider_access_id": "pa_or",
            "kind": "api_key",
            "secret_reference": "sec-gem",
            "enabled": true,
            "authorization": {
                "connection_ids": ["conn_or"],
                "models": [{"creator_id": "google", "model_id": "gemini-3-flash-preview"}]
            }
        }],
        "offerings": [{
            "offering_id": "off_gem",
            "provider_access_id": "pa_or",
            "identity_state": "confirmed",
            "model": {"creator_id": "google", "model_id": "gemini-3-flash-preview"},
            "enabled": true,
            "stale": false,
            "priority": 10
        }],
        "deployments": [{
            "deployment_id": "dep_gem",
            "offering_id": "off_gem",
            "connection_id": "conn_or",
            "wire_model_id": "google/gemini-3-flash-preview",
            "priority": 10
        }]
    });
    let store = MockModelRoutingStore::new(
        7,
        Some(json!({"revision": 1, "document": doc})),
        vec![("sec-gem", secret_ct)],
    );
    let resolver = StorageProviderResolver::new(store, SecretKeySource::Explicit(key));
    let route = resolver
        .resolve(&RouteLookup::for_model(7, "models/gemini-3-flash-preview"))
        .expect("models/ prefix must resolve against google/gemini-3-flash-preview");
    assert_eq!(route.creator_id, "google");
    assert_eq!(route.logical_model_id, "gemini-3-flash-preview");
    assert_eq!(route.wire_model_id, "google/gemini-3-flash-preview");
    assert_eq!(route.dialect, ProviderDialect::Gemini);
}

#[test]
fn shared_protocol_list_matches_dialect_and_diagnostics_list_gemini_and_local_cli() {
    for proto in tofu_model_routing::health::SUPPORTED_NATIVE_WIRE_PROTOCOLS {
        assert!(
            ProviderDialect::parse(proto).is_some(),
            "shared protocol {proto:?} must be accepted by ProviderDialect::parse"
        );
    }
    for proto in tofu_model_routing::health::GEMINI_WIRE_PROTOCOLS {
        assert_eq!(ProviderDialect::parse(proto), Some(ProviderDialect::Gemini));
    }

    let make_doc = |protocol: &str| {
        json!({
            "contract_version": MODEL_ROUTING_CONTRACT_VERSION,
            "revision": 1,
            "creators": [{"creator_id": "opencode", "name": "OpenCode"}],
            "models": [{"creator_id": "opencode", "model_id": "big-pickle"}],
            "revocation_history": [],
            "providers": [{"provider_id": "local_cli:opencode", "name": "OpenCode", "scope": "owner"}],
            "provider_accesses": [{"provider_access_id": "pa_oc", "provider_id": "local_cli:opencode", "enabled": true}],
            "connections": [{
                "connection_id": "conn_oc",
                "provider_access_id": "pa_oc",
                "base_url": "local-cli://opencode",
                "protocol": protocol,
                "enabled": true,
                "priority": 100
            }],
            "credentials": [{
                "credential_id": "cred_oc",
                "provider_access_id": "pa_oc",
                "kind": "local_identity",
                "enabled": true,
                "authorization": {"connection_ids": ["conn_oc"]}
            }],
            "offerings": [{
                "offering_id": "off_oc",
                "provider_access_id": "pa_oc",
                "identity_state": "confirmed",
                "model": {"creator_id": "opencode", "model_id": "big-pickle"},
                "enabled": true,
                "stale": false,
                "priority": 100
            }],
            "deployments": [{
                "deployment_id": "dep_oc",
                "offering_id": "off_oc",
                "connection_id": "conn_oc",
                "wire_model_id": "opencode/big-pickle",
                "priority": 100
            }]
        })
    };
    let key = test_fernet_key();
    let cli_resolver = StorageProviderResolver::new(
        MockModelRoutingStore::new(
            7,
            Some(json!({"revision": 1, "document": make_doc("local_cli")})),
            vec![],
        ),
        SecretKeySource::Explicit(key.clone()),
    );
    let cli_err = cli_resolver
        .resolve(&RouteLookup::for_model(7, "opencode/big-pickle"))
        .unwrap_err();
    assert_eq!(cli_err.kind, RouteResolveErrorKind::UnsupportedProtocol);
    assert!(cli_err.detail.contains("local_cli"), "{}", cli_err.detail);
    assert!(cli_err.detail.contains("Gemini"), "{}", cli_err.detail);

    let unknown_resolver = StorageProviderResolver::new(
        MockModelRoutingStore::new(
            7,
            Some(json!({"revision": 1, "document": make_doc("grpc_custom")})),
            vec![],
        ),
        SecretKeySource::Explicit(key),
    );
    let unknown_err = unknown_resolver
        .resolve(&RouteLookup::for_model(7, "opencode/big-pickle"))
        .unwrap_err();
    assert_eq!(unknown_err.kind, RouteResolveErrorKind::UnsupportedProtocol);
    assert!(
        unknown_err
            .detail
            .contains("(Chat/Responses/Anthropic/Gemini)"),
        "{}",
        unknown_err.detail
    );
    assert!(
        !unknown_err
            .detail
            .contains("only configured for a local_cli"),
        "{}",
        unknown_err.detail
    );
}

#[cfg(unix)]
fn make_fifo(path: &Path) {
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("spawn mkfifo");
    assert!(status.success(), "mkfifo failed for {}", path.display());
}

#[cfg(unix)]
fn run_nonblocking<T: Send + 'static>(
    fifo: &Path,
    label: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::sync::mpsc;
    use std::time::Duration;
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(Duration::from_secs(3)) {
        Ok(value) => {
            let _ = handle.join();
            value
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = handle.join();
            panic!("{label}: worker thread panicked on FIFO");
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(fifo);
            let _ = handle.join();
            panic!("{label}: blocked on FIFO");
        }
    }
}

#[cfg(unix)]
#[test]
fn secret_key_source_refuses_symlink_fifo_and_oversized_key_files() {
    use std::io::Write as _;
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let key_path = dir.path().join(SECRET_KEY_FILE);
    let outside = dir.path().join("outside.key");
    std::fs::write(&outside, b"outside-secret-key").unwrap();
    symlink(&outside, &key_path).unwrap();
    let source = SecretKeySource::ConfigDir(dir.path().to_path_buf());
    assert!(
        source.resolve_key_bytes().is_err(),
        "symlinked secret key file must be rejected"
    );

    std::fs::remove_file(&key_path).unwrap();
    make_fifo(&key_path);
    let fifo_source = SecretKeySource::ConfigDir(dir.path().to_path_buf());
    let fifo_result = run_nonblocking(&key_path, "secret key", move || {
        fifo_source.resolve_key_bytes()
    });
    assert!(
        fifo_result.is_err(),
        "FIFO secret key file must be rejected without blocking"
    );

    std::fs::remove_file(&key_path).unwrap();
    let mut file = std::fs::File::create(&key_path).unwrap();
    file.write_all(b"k").unwrap();
    file.set_len((tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES + 1) as u64)
        .unwrap();
    drop(file);
    let oversized_source = SecretKeySource::ConfigDir(dir.path().to_path_buf());
    assert!(
        oversized_source.resolve_key_bytes().is_err(),
        "oversized secret key file must be rejected"
    );
}

#[test]
fn aa_snapshot_loader_reads_fresh_exact_evidence_from_config_or_data_root() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("aa_index")).unwrap();
    let now = now_seconds_f64();
    let payload = json!({
        "schema": AA_CACHE_SCHEMA,
        "fetched_at": now,
        "index_version": 5.1,
        "models": [{
            "aa_name": "GPT-6.3 Astra (Max)",
            "aa_slug": "gpt-6-3-astra",
            "aa_creator": "OpenAI",
            "intelligence": 64.0
        }, {
            "aa_name": "GPT-6.3 Astra (Low)",
            "aa_slug": "gpt-6-3-astra-low",
            "aa_creator": "OpenAI",
            "intelligence": 43.0
        }]
    });
    std::fs::write(
        dir.path().join("aa_index").join("models.json"),
        serde_json::to_vec(&payload).unwrap(),
    )
    .unwrap();

    for root in [dir.path().to_path_buf(), dir.path().join("config")] {
        let (index, rows, fetched_at) =
            load_fresh_aa_snapshot(&root, now).expect("fresh AA snapshot");
        assert_eq!(
            index.exact_intelligence(
                &rows,
                fetched_at,
                now,
                "openai",
                "gpt-6.3-astra",
                Some("GPT-6.3 Astra"),
            ),
            Some(64.0)
        );
        assert_eq!(
            index.exact_intelligence(&rows, fetched_at, now, "google", "gpt-6.3-astra", None,),
            None
        );
    }
    assert!(load_fresh_aa_snapshot(dir.path(), now + AA_CACHE_TTL_SECS + 1.0).is_none());
}

#[test]
fn cheap_compaction_ranking_uses_fresh_exact_aa_intelligence_for_price_ties() {
    let key = test_fernet_key();
    let mut authority = sample_authority_for_dialects(json!([]), true);
    let doc = authority["document"].as_object_mut().unwrap();
    for model in doc["models"].as_array_mut().unwrap() {
        if matches!(model["model_id"].as_str(), Some("gpt-4.1" | "o3")) {
            model["capabilities"] = json!(["text", "cheap"]);
        }
    }
    for offering in doc["offerings"].as_array_mut().unwrap() {
        if matches!(
            offering["offering_id"].as_str(),
            Some("off-gpt41" | "off-o3")
        ) {
            offering["capabilities"] = json!(["text", "cheap"]);
            offering["actual_pricing"] = json!({
                "input": 1.0,
                "output": 10.0,
                "currency": "USD",
                "unit": "per_million_tokens"
            });
        }
    }
    let ct_openai = seal_secret(
        "sk-cheap-openai-secret",
        7,
        "sec-openai-1",
        &key,
        [9u8; 16],
        100,
    )
    .unwrap();
    let store = MockModelRoutingStore::new(7, Some(authority), vec![("sec-openai-1", ct_openai)]);
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("aa_index")).unwrap();
    let now = now_seconds_f64();
    std::fs::write(
        dir.path().join("aa_index").join("models.json"),
        serde_json::to_vec(&json!({
            "schema": AA_CACHE_SCHEMA,
            "fetched_at": now,
            "index_version": 5.1,
            "models": [
                {
                    "aa_name": "GPT-4.1 (Max)",
                    "aa_slug": "gpt-4-1",
                    "aa_creator": "OpenAI",
                    "intelligence": 60.0
                },
                {
                    "aa_name": "o3 (Max)",
                    "aa_slug": "o3",
                    "aa_creator": "OpenAI",
                    "intelligence": 95.0
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let resolver = StorageProviderResolver::new(store, SecretKeySource::Explicit(key))
        .with_aa_cache_root(dir.path().to_path_buf());
    let (model, routes) = resolver
        .resolve_cheap_compaction_routes_vs_main(7, "", None)
        .expect("resolve cheap route")
        .expect("a cheap route");
    assert_eq!(model, "o3");
    assert!(!routes.is_empty());
}

#[test]
fn oauth_codex_live_grants_route_gpt_6_3_astra_ahead_of_api_key_fallback() {
    // 1. Live-reconciled `authorization.models` authorizes newly launched
    // Codex models alongside historical `codex_account_grants`, while
    // unlisted models stay denied.
    let cred = json!({
        "credential_id": "cred_codex",
        "kind": "oauth",
        "authorization": {
            "connection_ids": ["conn_codex"],
            "models": [
                {"creator_id": "openai", "model_id": "gpt-6.3-astra"},
                {"creator_id": "openai", "model_id": "gpt-6-luna"}
            ],
            "codex_account_grants": {
                "fp-acct": [
                    {"creator_id": "openai", "model_id": "gpt-6-luna", "wire_model_id": "gpt-6-luna"}
                ]
            }
        }
    });
    let revocations = HashMap::new();
    assert!(matches!(
        check_credential_authorization(
            cred.as_object().unwrap(),
            "conn_codex",
            "openai",
            "gpt-6.3-astra",
            "off-codex-astra",
            false,
            "gpt-6.3-astra",
            &revocations
        ),
        AuthCheck::Allowed
    ));
    assert!(matches!(
        check_credential_authorization(
            cred.as_object().unwrap(),
            "conn_codex",
            "openai",
            "gpt-6-luna",
            "off-codex-luna",
            false,
            "gpt-6-luna",
            &revocations
        ),
        AuthCheck::Allowed
    ));
    assert!(matches!(
        check_credential_authorization(
            cred.as_object().unwrap(),
            "conn_codex",
            "openai",
            "gpt-9-unlisted",
            "off-codex-unlisted",
            false,
            "gpt-9-unlisted",
            &revocations
        ),
        AuthCheck::Denied
    ));

    // 2. resolve_all includes native oauth_codex first and sub_credit_codex
    // second for gpt-6.3-astra so native OAuth serves directly and API-key
    // stays as sibling failover.
    let key = test_fernet_key();
    let oauth_secret = seal_secret(
        r#"{"access_token":"codex-access-fixture","account_id":"acct-1","expire":4102444800.0,"type":"codex"}"#,
        7,
        "sec-codex",
        &key,
        [3u8; 16],
        100,
    )
    .unwrap();
    let api_secret =
        seal_secret("sk-credit-fixture", 7, "sec-credit", &key, [4u8; 16], 100).unwrap();
    let authority = json!({
        "revision": 3,
        "document": {
            "contract_version": MODEL_ROUTING_CONTRACT_VERSION,
            "revision": 3,
            "creators": [{"creator_id": "openai", "name": "OpenAI"}],
            "models": [
                {"creator_id": "openai", "model_id": "gpt-6.3-astra", "display_name": "GPT-6.3 Astra", "capabilities": ["text"], "context_window": 1050000, "quality_rank": 90.0}
            ],
            "providers": [
                {"provider_id": "oauth_codex", "name": "ChatGPT (Codex subscription)", "scope": "owner"},
                {"provider_id": "sub_credit_codex", "name": "ChatGPT (Codex) API", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-codex", "provider_id": "oauth_codex", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa-credit", "provider_id": "sub_credit_codex", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "conn_codex", "provider_access_id": "pa-codex", "base_url": "https://chatgpt.com/backend-api/codex", "protocol": "openai_responses", "enabled": true, "priority": 10, "extra_headers": {}},
                {"connection_id": "conn_credit", "provider_access_id": "pa-credit", "base_url": "https://api.openai.com/v1", "protocol": "openai_responses", "enabled": true, "priority": 10, "extra_headers": {}}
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
                        "models": [{"creator_id": "openai", "model_id": "gpt-6.3-astra"}],
                        "codex_account_grants": {
                            "fp-acct": [{"creator_id": "openai", "model_id": "gpt-6.3-astra", "wire_model_id": "gpt-6.3-astra"}]
                        }
                    }
                },
                {
                    "credential_id": "cred_credit",
                    "provider_access_id": "pa-credit",
                    "kind": "api_key",
                    "enabled": true,
                    "secret_reference": "sec-credit",
                    "authorization": {
                        "connection_ids": ["conn_credit"],
                        "models": [{"creator_id": "openai", "model_id": "gpt-6.3-astra"}]
                    }
                }
            ],
            "offerings": [
                {"offering_id": "off-codex-astra", "provider_access_id": "pa-codex", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6.3-astra"}, "capabilities": ["text"], "context_window": 1050000, "enabled": true, "stale": false, "priority": 10},
                {"offering_id": "off-credit-astra", "provider_access_id": "pa-credit", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6.3-astra"}, "capabilities": ["text"], "context_window": 1050000, "enabled": true, "stale": false, "priority": 20}
            ],
            "deployments": [
                {"deployment_id": "dep-codex-astra", "offering_id": "off-codex-astra", "connection_id": "conn_codex", "wire_model_id": "gpt-6.3-astra", "identity_confidence": "high", "probe_status": "unprobed"},
                {"deployment_id": "dep-credit-astra", "offering_id": "off-credit-astra", "connection_id": "conn_credit", "wire_model_id": "gpt-6.3-astra", "identity_confidence": "high", "probe_status": "unprobed"}
            ],
            "revocation_history": []
        }
    });
    struct StaticOAuthStore;
    impl crate::engine::oauth::OAuthSecretStore for StaticOAuthStore {
        fn read_ciphertext(
            &self,
            _owner_user_id: u64,
            _tenant_id: &str,
            _secret_reference: &str,
        ) -> Result<Option<String>, RouteResolveError> {
            Ok(None)
        }
        fn write_ciphertext(
            &self,
            _owner_user_id: u64,
            _tenant_id: &str,
            _secret_reference: &str,
            _ciphertext: &str,
        ) -> Result<(), RouteResolveError> {
            Ok(())
        }
    }
    let oauth_mgr = crate::engine::oauth::OAuthTokenManager::new(
        Arc::new(StaticOAuthStore),
        Arc::new(crate::engine::oauth::RustlsOAuthRefreshTransport::default()),
        SecretKeySource::Explicit(key.clone()),
    );
    let store = MockModelRoutingStore::new(
        7,
        Some(authority),
        vec![("sec-codex", oauth_secret), ("sec-credit", api_secret)],
    );
    let resolver = StorageProviderResolver::new(store, SecretKeySource::Explicit(key))
        .with_oauth_manager(oauth_mgr);
    let routes = resolver
        .resolve_all(&RouteLookup::for_model(7, "gpt-6.3-astra"))
        .expect("oauth_codex and api-key routes resolve");
    assert_eq!(routes.len(), 2, "{routes:?}");
    assert_eq!(routes[0].provider_id, "oauth_codex");
    assert_eq!(routes[0].credential_id, "cred_codex");
    assert_eq!(routes[1].provider_id, "sub_credit_codex");
    assert_eq!(routes[1].credential_id, "cred_credit");
}

#[test]
fn resolve_diverse_review_panel_routes_uses_offering_id_and_excludes_author_and_media() {
    let key = test_fernet_key();
    let api_secret = seal_secret("sk-test-panel-key", 7, "sec-1", &key, [7u8; 16], 100).unwrap();
    let authority = json!({
        "revision": 3,
        "document": {
            "contract_version": MODEL_ROUTING_CONTRACT_VERSION,
            "revision": 3,
            "creators": [
                {"creator_id": "deepseek", "name": "DeepSeek"},
                {"creator_id": "openai", "name": "OpenAI"},
                {"creator_id": "google", "name": "Google"}
            ],
            "models": [
                {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214", "capabilities": ["text"], "context_window": 128000},
                {"creator_id": "openai", "model_id": "gpt-5.4", "capabilities": ["text", "vision"], "context_window": 256000},
                {"creator_id": "google", "model_id": "gemini-3.5-pro", "capabilities": ["text", "vision"], "context_window": 1000000},
                {"creator_id": "openai", "model_id": "gpt-image-2", "capabilities": ["image_gen"], "context_window": 0},
                {"creator_id": "alibaba", "model_id": "qwen-audio-3.0-realtime-plus", "capabilities": ["text"], "context_window": 64000},
                {"creator_id": "google", "model_id": "gemini-decision-1", "capabilities": ["text"], "context_window": 64000}
            ],
            "providers": [
                {"provider_id": "opencode_go", "name": "OpenCode", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-1", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "conn-1", "provider_access_id": "pa-1", "base_url": "https://api.example.com/v1", "protocol": "openai_chat", "enabled": true, "priority": 10, "extra_headers": {}}
            ],
            "credentials": [
                {
                    "credential_id": "cred-1",
                    "provider_access_id": "pa-1",
                    "kind": "api_key",
                    "enabled": true,
                    "secret_reference": "sec-1",
                    "authorization": {
                        "connection_ids": ["conn-1"],
                        "models": [
                            {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"},
                            {"creator_id": "openai", "model_id": "gpt-5.4"},
                            {"creator_id": "google", "model_id": "gemini-3.5-pro"},
                            {"creator_id": "openai", "model_id": "gpt-image-2"}
                        ]
                    }
                }
            ],
            "offerings": [
                {"offering_id": "off-ds", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"}, "capabilities": ["text"], "enabled": true, "priority": 10},
                {"offering_id": "off-oai", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-5.4"}, "capabilities": ["text", "vision"], "enabled": true, "priority": 20},
                {"offering_id": "off-gem", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3.5-pro"}, "capabilities": ["text", "vision"], "enabled": true, "priority": 30},
                {"offering_id": "off-img", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-image-2"}, "capabilities": ["image_gen"], "enabled": true, "priority": 5},
                {"offering_id": "off-aud", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "alibaba", "model_id": "qwen-audio-3.0-realtime-plus"}, "capabilities": ["text"], "enabled": true, "priority": 2},
                {"offering_id": "off-dec", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-decision-1"}, "capabilities": ["text"], "enabled": true, "priority": 3}
            ],
            "deployments": [
                {"deployment_id": "dep-ds", "offering_id": "off-ds", "connection_id": "conn-1", "wire_model_id": "deepseek-v4.1-flash-1214", "identity_confidence": "high", "probe_status": "unprobed"},
                {"deployment_id": "dep-oai", "offering_id": "off-oai", "connection_id": "conn-1", "wire_model_id": "gpt-5.4", "identity_confidence": "high", "probe_status": "unprobed"},
                {"deployment_id": "dep-gem", "offering_id": "off-gem", "connection_id": "conn-1", "wire_model_id": "gemini-3.5-pro", "identity_confidence": "high", "probe_status": "unprobed"},
                {"deployment_id": "dep-img", "offering_id": "off-img", "connection_id": "conn-1", "wire_model_id": "gpt-image-2", "identity_confidence": "high", "probe_status": "unprobed"},
                {"deployment_id": "dep-aud", "offering_id": "off-aud", "connection_id": "conn-1", "wire_model_id": "qwen-audio-3.0-realtime-plus", "identity_confidence": "high", "probe_status": "unprobed"},
                {"deployment_id": "dep-dec", "offering_id": "off-dec", "connection_id": "conn-1", "wire_model_id": "gemini-decision-1", "identity_confidence": "high", "probe_status": "unprobed"}
            ],
            "revocation_history": []
        }
    });
    let store = MockModelRoutingStore::new(7, Some(authority), vec![("sec-1", api_secret)]);
    let resolver = StorageProviderResolver::new(store, SecretKeySource::Explicit(key));
    let panel = resolver
        .resolve_diverse_review_panel_routes(7, "default", Some("deepseek-v4.1-flash-1214"), &[], 3)
        .expect("panel resolves");
    assert_eq!(panel.len(), 3, "{panel:?}");
    // Non-excluded distinct families come first; image_gen, realtime audio, and decision models are excluded.
    assert!(panel.iter().all(|(m, _, _)| m != "gpt-image-2"
        && m != "qwen-audio-3.0-realtime-plus"
        && m != "gemini-decision-1"));
    assert_ne!(panel[0].0, "deepseek-v4.1-flash-1214");
    assert_ne!(panel[1].0, "deepseek-v4.1-flash-1214");
    assert_ne!(panel[0].1, panel[1].1);
}

#[test]
fn resolve_diverse_review_panel_strictly_honors_explicit_models_and_filters_unsolicited_and_open_routes(
) {
    let key = test_fernet_key();
    let api_secret = seal_secret("sk-test-panel-strict", 7, "sec-1", &key, [8u8; 16], 100).unwrap();
    let authority = json!({
        "revision": 4,
        "document": {
            "contract_version": MODEL_ROUTING_CONTRACT_VERSION,
            "revision": 4,
            "creators": [
                {"creator_id": "openai", "name": "OpenAI"},
                {"creator_id": "google", "name": "Google"},
                {"creator_id": "zhipu", "name": "Zhipu"},
                {"creator_id": "custom", "name": "Custom"}
            ],
            "models": [
                {"creator_id": "openai", "model_id": "gpt-5.4", "capabilities": ["text"], "context_window": 256000},
                {"creator_id": "google", "model_id": "gemini-3.5-pro", "capabilities": ["text"], "context_window": 1000000},
                {"creator_id": "zhipu", "model_id": "glm-5.3-fast", "capabilities": ["text"], "context_window": 200000},
                {"creator_id": "custom", "model_id": "jev-1.14", "capabilities": ["text"], "context_window": 128000, "metadata_provenance": "unverified"}
            ],
            "providers": [
                {"provider_id": "opencode_go", "name": "OpenCode Go", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-1", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "conn-1", "provider_access_id": "pa-1", "base_url": "https://api.example.com/v1", "protocol": "openai_chat", "enabled": true, "priority": 10, "extra_headers": {}}
            ],
            "credentials": [
                {
                    "credential_id": "cred-1",
                    "provider_access_id": "pa-1",
                    "kind": "api_key",
                    "enabled": true,
                    "secret_reference": "sec-1",
                    "authorization": {
                        "connection_ids": ["conn-1"],
                        "models": [
                            {"creator_id": "openai", "model_id": "gpt-5.4"},
                            {"creator_id": "google", "model_id": "gemini-3.5-pro"},
                            {"creator_id": "zhipu", "model_id": "glm-5.3-fast"},
                            {"creator_id": "custom", "model_id": "jev-1.14"}
                        ]
                    }
                }
            ],
            "offerings": [
                {"offering_id": "off-oai", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-5.4"}, "capabilities": ["text"], "enabled": true, "enablement_source": "owner_explicit", "priority": 20},
                {"offering_id": "off-gem", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3.5-pro"}, "capabilities": ["text"], "enabled": true, "enablement_source": "owner_explicit", "priority": 30},
                {"offering_id": "off-glm", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "zhipu", "model_id": "glm-5.3-fast"}, "capabilities": ["text"], "enabled": true, "enablement_source": "auto_admitted", "priority": 1},
                {"offering_id": "off-jev", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "custom", "model_id": "jev-1.14"}, "capabilities": ["text"], "enabled": true, "metadata_provenance": "unverified", "priority": 2}
            ],
            "deployments": [
                {"deployment_id": "dep-oai", "offering_id": "off-oai", "connection_id": "conn-1", "wire_model_id": "gpt-5.4", "identity_confidence": "high", "probe_status": "unprobed"},
                {"deployment_id": "dep-gem", "offering_id": "off-gem", "connection_id": "conn-1", "wire_model_id": "gemini-3.5-pro", "identity_confidence": "high", "probe_status": "unprobed"},
                {"deployment_id": "dep-glm", "offering_id": "off-glm", "connection_id": "conn-1", "wire_model_id": "glm-5.3-fast", "identity_confidence": "high", "probe_status": "unprobed"},
                {"deployment_id": "dep-jev", "offering_id": "off-jev", "connection_id": "conn-1", "wire_model_id": "jev-1.14", "identity_confidence": "high", "probe_status": "unprobed"}
            ],
            "revocation_history": []
        }
    });
    let store = MockModelRoutingStore::new(7, Some(authority), vec![("sec-1", api_secret)]);
    let resolver = StorageProviderResolver::new(store, SecretKeySource::Explicit(key));

    // 1. Explicit `requested_models` MUST NOT pad with unrequested models even when max_panel_size is larger.
    let explicit = resolver
        .resolve_diverse_review_panel_routes(7, "default", None, &["gpt-5.4".to_owned()], 16)
        .expect("explicit panel resolves");
    let explicit_ids: Vec<&str> = explicit.iter().map(|(m, _, _)| m.as_str()).collect();
    assert_eq!(explicit_ids, vec!["gpt-5.4"]);

    // 2. Unsolicited auto-panel MUST exclude `auto_admitted` (glm-5.3-fast) and `unverified` (jev-1.14).
    let auto_panel = resolver
        .resolve_diverse_review_panel_routes(7, "default", None, &[], 16)
        .expect("auto panel resolves");
    let auto_ids: Vec<&str> = auto_panel.iter().map(|(m, _, _)| m.as_str()).collect();
    assert_eq!(auto_ids, vec!["gpt-5.4", "gemini-3.5-pro"]);

    // 3. Health-aware auto-panel skips models whose endpoints are CircuitState::Open.
    let cb = ProviderCircuitBreaker::new(1, std::time::Duration::from_secs(60));
    let oai_target = WireEndpointTarget::from_resolved(auto_panel[0].2[0].clone(), 1);
    cb.record_transient_failure_for_owner(7, &oai_target.endpoint_key());
    let healthy_panel = resolver
        .resolve_diverse_review_panel_routes_with_health(7, "default", None, &[], 16, Some(&cb))
        .expect("healthy panel resolves");
    let healthy_ids: Vec<&str> = healthy_panel.iter().map(|(m, _, _)| m.as_str()).collect();
    assert_eq!(healthy_ids, vec!["gemini-3.5-pro"]);
}

#[test]
fn cheap_compaction_prefers_owner_offerings_over_auto_admitted_and_excludes_unverified() {
    let key = test_fernet_key();
    let api_secret = seal_secret("sk-cheap-discipline", 7, "sec-1", &key, [11u8; 16], 100).unwrap();
    let authority = json!({
        "revision": 2,
        "document": {
            "contract_version": MODEL_ROUTING_CONTRACT_VERSION,
            "revision": 2,
            "creators": [
                {"creator_id": "openai", "name": "OpenAI"},
                {"creator_id": "zhipu", "name": "Zhipu"},
                {"creator_id": "custom", "name": "Custom"}
            ],
            "models": [
                {"creator_id": "openai", "model_id": "gpt-5-mini", "capabilities": ["text", "cheap"], "context_window": 256000},
                {"creator_id": "zhipu", "model_id": "glm-5.3-fast", "capabilities": ["text", "cheap"], "context_window": 200000},
                {"creator_id": "custom", "model_id": "mystery-cheap", "capabilities": ["text", "cheap"], "context_window": 128000, "metadata_provenance": "unverified"}
            ],
            "providers": [
                {"provider_id": "opencode_go", "name": "OpenCode Go", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-1", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "conn-1", "provider_access_id": "pa-1", "base_url": "https://api.example.com/v1", "protocol": "openai_chat", "enabled": true, "priority": 10, "extra_headers": {}}
            ],
            "credentials": [
                {
                    "credential_id": "cred-1",
                    "provider_access_id": "pa-1",
                    "kind": "api_key",
                    "enabled": true,
                    "secret_reference": "sec-1",
                    "authorization": {
                        "connection_ids": ["conn-1"],
                        "models": [
                            {"creator_id": "openai", "model_id": "gpt-5-mini"},
                            {"creator_id": "zhipu", "model_id": "glm-5.3-fast"},
                            {"creator_id": "custom", "model_id": "mystery-cheap"}
                        ]
                    }
                }
            ],
            "offerings": [
                {"offering_id": "off-owner", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-5-mini"}, "capabilities": ["text", "cheap"], "actual_pricing": {"input": 0.5, "output": 2.0}, "enabled": true, "enablement_source": "owner_explicit", "priority": 50},
                {"offering_id": "off-auto", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "zhipu", "model_id": "glm-5.3-fast"}, "capabilities": ["text", "cheap"], "actual_pricing": {"input": 0.01, "output": 0.02}, "enabled": true, "enablement_source": "auto_admitted", "priority": 1},
                {"offering_id": "off-unv", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "custom", "model_id": "mystery-cheap"}, "capabilities": ["text", "cheap"], "actual_pricing": {"input": 0.001, "output": 0.001}, "enabled": true, "metadata_provenance": "unverified", "priority": 1}
            ],
            "deployments": [
                {"deployment_id": "dep-owner", "offering_id": "off-owner", "connection_id": "conn-1", "wire_model_id": "gpt-5-mini", "identity_confidence": "high", "probe_status": "unprobed"},
                {"deployment_id": "dep-auto", "offering_id": "off-auto", "connection_id": "conn-1", "wire_model_id": "glm-5.3-fast", "identity_confidence": "high", "probe_status": "unprobed"},
                {"deployment_id": "dep-unv", "offering_id": "off-unv", "connection_id": "conn-1", "wire_model_id": "mystery-cheap", "identity_confidence": "high", "probe_status": "unprobed"}
            ],
            "revocation_history": []
        }
    });
    let store = MockModelRoutingStore::new(7, Some(authority), vec![("sec-1", api_secret)]);
    let resolver = StorageProviderResolver::new(store, SecretKeySource::Explicit(key));
    let (chosen, routes) = resolver
        .resolve_cheap_compaction_routes_vs_main(7, "", None)
        .expect("cheap route resolves")
        .expect("some cheap route");
    assert_eq!(chosen, "gpt-5-mini");
    assert!(!routes.is_empty());
}
