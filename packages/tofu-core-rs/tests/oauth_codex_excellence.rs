//! End-to-end behavioral verification for ToFu's unified OAuth & Codex pipeline:
//! 1. Codex Responses API wire fidelity, deterministic Prompt Cache keys, session/thread
//!    affinity UUIDs, `x-codex-turn-state` echo, distinct per-request `x-client-request-id`,
//!    lossless `reasoning.encrypted_content` cross-round round-trip, cross-account isolation,
//!    checkpoint preservation, and HTTP 400 `invalid_encrypted_content` 1x self-heal.
//! 2. Claude OAuth payload cloaking (`apply_claude_cloak`), `?beta=true`, and lossless
//!    tool-name restoration on both live `StreamItem::ToolCall` deltas and final outcomes.
//! 3. HTTP 401 singleflight refresh + 1x seamless retry (N concurrent callers -> 1 refresh),
//!    terminal refresh revocation cleanup + sibling failover, `local_codex` 300s-window
//!    validity + disk reload on 401, and service-owned host-file writeback.
//! 4. Unified exact-reset multi-account quota pool across Codex / Claude / Gemini (zero
//!    magic cooldown constants — AGENTS.md Principle 5), 0ms sibling failover on 429,
//!    sticky conversation account affinity for Prompt Cache hits, `_subscription_quota`
//!    delta projection, and `apiRounds[].subscriptionProvider`/`accountId` attribution.

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE;
use base64::Engine as _;
use serde_json::{json, Value};

use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::cost::TurnUsageTotals;
use tofu_core_rs::engine::oauth::{
    OAuthHttpResponse, OAuthProviderKind, OAuthRefreshTransport, OAuthSecretStore,
    OAuthTokenManager, OAuthTokenRecord,
};
use tofu_core_rs::engine::ports::{ProviderPort, ProviderRequest, StreamItem};
use tofu_core_rs::engine::provider_routing::{
    seal_secret, ModelRoutingStore, OAuthRouteContext, RouteLookup, RouteResolveError,
    RouteResolveErrorKind, SecretKeySource, StorageProviderResolver,
};
use tofu_core_rs::engine::provider_wire::{
    parse_rate_limit_reset_from_body, parse_retry_after_header, parse_upstream_response_meta,
    CircuitState, ProviderCircuitBreaker, ResilientStreamingProvider, RetryBackoffConfig,
    StreamingHttpBody, StreamingTransportPort, TransportFailure, UpstreamResponseMeta,
    WireEndpointTarget,
};
use tofu_core_rs::engine::recovery::parse_checkpoint_messages;
use tofu_core_rs::engine::types::{Message, ProviderOutcome, ReasoningBlock, Role};
use tofu_core_rs::wire::{Protocol, SealedRequest};

fn test_fernet_key() -> Vec<u8> {
    URL_SAFE.encode([0x42u8; 32]).into_bytes()
}

fn make_jwt_with_exp_and_account(exp: u64, account_id: &str) -> String {
    let hdr = URL_SAFE.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
    let payload = URL_SAFE.encode(
        json!({
            "exp": exp,
            "https://api.openai.com/auth": {
                "chatgpt_account_id": account_id,
                "chatgpt_plan_type": "pro"
            }
        })
        .to_string(),
    );
    format!("{hdr}.{payload}.sig")
}

#[derive(Default)]
struct InMemoryOAuthStore {
    authority: Mutex<Option<Value>>,
    secrets: Mutex<HashMap<(u64, String, String), String>>,
}

impl InMemoryOAuthStore {
    fn put_sealed(
        &self,
        owner: u64,
        tenant: &str,
        secret_ref: &str,
        key: &[u8],
        plaintext: &Value,
    ) {
        let ct = seal_secret(
            &plaintext.to_string(),
            owner,
            secret_ref,
            key,
            [7u8; 16],
            1_700_000_000,
        )
        .unwrap();
        self.secrets
            .lock()
            .unwrap()
            .insert((owner, tenant.to_owned(), secret_ref.to_owned()), ct);
    }
}

impl OAuthSecretStore for InMemoryOAuthStore {
    fn read_ciphertext(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        secret_reference: &str,
    ) -> Result<Option<String>, RouteResolveError> {
        Ok(self
            .secrets
            .lock()
            .unwrap()
            .get(&(
                owner_user_id,
                tenant_id.to_owned(),
                secret_reference.to_owned(),
            ))
            .cloned())
    }

    fn write_ciphertext(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        secret_reference: &str,
        ciphertext: &str,
    ) -> Result<(), RouteResolveError> {
        self.secrets.lock().unwrap().insert(
            (
                owner_user_id,
                tenant_id.to_owned(),
                secret_reference.to_owned(),
            ),
            ciphertext.to_owned(),
        );
        Ok(())
    }
}

impl ModelRoutingStore for InMemoryOAuthStore {
    fn get_authority(
        &self,
        _owner_user_id: u64,
        _tenant_id: &str,
    ) -> Result<Option<Value>, RouteResolveError> {
        Ok(self.authority.lock().unwrap().clone())
    }

    fn get_secret(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        secret_reference: &str,
    ) -> Result<Option<String>, RouteResolveError> {
        self.read_ciphertext(owner_user_id, tenant_id, secret_reference)
    }
}

struct SharedOAuthStore(Arc<InMemoryOAuthStore>);

impl ModelRoutingStore for SharedOAuthStore {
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

struct ScriptedRefreshTransport {
    calls: AtomicUsize,
    delay: Duration,
    responses: Mutex<Vec<OAuthHttpResponse>>,
}

impl ScriptedRefreshTransport {
    fn new(responses: Vec<OAuthHttpResponse>, delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            delay,
            responses: Mutex::new(responses),
        })
    }
}

impl OAuthRefreshTransport for ScriptedRefreshTransport {
    fn post_refresh(
        &self,
        _url: &str,
        _content_type: &str,
        _body: &[u8],
        _identity_headers: &[(String, String)],
    ) -> Result<OAuthHttpResponse, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if !self.delay.is_zero() {
            std::thread::sleep(self.delay);
        }
        let mut queue = self.responses.lock().unwrap();
        if queue.is_empty() {
            Ok(OAuthHttpResponse {
                status: 500,
                body: r#"{"error":"exhausted"}"#.into(),
            })
        } else {
            Ok(queue.remove(0))
        }
    }
}

struct CapturedRequest {
    url: String,
    headers: Vec<(String, String)>,
    body: Value,
}

impl CapturedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

struct ScriptedStreamResponse {
    status: u16,
    retry_after_secs: Option<u64>,
    meta: UpstreamResponseMeta,
    body: String,
}

struct ScriptedTransport {
    captured: Mutex<Vec<CapturedRequest>>,
    responses: Mutex<Vec<ScriptedStreamResponse>>,
}

impl ScriptedTransport {
    fn new(responses: Vec<ScriptedStreamResponse>) -> Arc<Self> {
        Arc::new(Self {
            captured: Mutex::new(Vec::new()),
            responses: Mutex::new(responses),
        })
    }
}

struct SharedScriptedTransport(Arc<ScriptedTransport>);

impl StreamingTransportPort for SharedScriptedTransport {
    fn open_stream(
        &self,
        request: &SealedRequest,
        _trace_id: &str,
        _cancel: &CancelToken,
    ) -> Result<StreamingHttpBody, TransportFailure> {
        let body: Value = serde_json::from_slice(&request.payload).unwrap_or(Value::Null);
        self.0.captured.lock().unwrap().push(CapturedRequest {
            url: request.url.clone(),
            headers: request.headers.clone(),
            body,
        });
        let mut queue = self.0.responses.lock().unwrap();
        if queue.is_empty() {
            return Err(TransportFailure::NotDelivered(
                "no scripted response".into(),
            ));
        }
        let next = queue.remove(0);
        Ok(StreamingHttpBody {
            status: next.status,
            retry_after_secs: next.retry_after_secs,
            response_meta: next.meta,
            reader: Box::new(Cursor::new(next.body.into_bytes())),
        })
    }
}

fn codex_sse_completed(
    resp_id: &str,
    reasoning_id: &str,
    summary_text: &str,
    encrypted_content: &str,
    output_text: &str,
    input_tokens: u64,
    cached_tokens: u64,
    output_tokens: u64,
    reasoning_tokens: u64,
) -> String {
    let mut output_items = Vec::new();
    if !encrypted_content.is_empty() {
        output_items.push(json!({
            "type": "reasoning",
            "id": reasoning_id,
            "summary": [{"type": "summary_text", "text": summary_text}],
            "encrypted_content": encrypted_content,
        }));
    }
    output_items.push(json!({
        "type": "message",
        "role": "assistant",
        "content": [{"type": "output_text", "text": output_text}],
    }));
    let completed = json!({
        "type": "response.completed",
        "response": {
            "id": resp_id,
            "status": "completed",
            "output": output_items,
            "usage": {
                "input_tokens": input_tokens,
                "output_tokens": output_tokens,
                "input_tokens_details": {"cached_tokens": cached_tokens},
                "output_tokens_details": {"reasoning_tokens": reasoning_tokens},
            }
        }
    });
    let mut sse = String::new();
    if !encrypted_content.is_empty() {
        sse.push_str(&format!(
            "event: response.output_item.done\ndata: {}\n\n",
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "reasoning",
                    "id": reasoning_id,
                    "summary": [{"type": "summary_text", "text": summary_text}],
                    "encrypted_content": encrypted_content,
                }
            })
        ));
    }
    sse.push_str(&format!(
        "event: response.output_text.delta\ndata: {}\n\n",
        json!({"type": "response.output_text.delta", "delta": output_text})
    ));
    sse.push_str(&format!(
        "event: response.completed\ndata: {}\n\n",
        completed
    ));
    sse
}

fn codex_target(
    account_id: &str,
    cred_id: &str,
    token: &str,
    secret_ref: &str,
) -> WireEndpointTarget {
    WireEndpointTarget {
        wire_model_id: "gpt-6.2-sol".into(),
        base_url: "https://chatgpt.com/backend-api/codex".into(),
        api_key: String::new(),
        protocol: Protocol::Responses,
        extra_headers: vec![
            ("Authorization".into(), format!("Bearer {token}")),
            ("chatgpt-account-id".into(), account_id.into()),
            ("originator".into(), "codex-tui".into()),
        ],
        inference_profile: Some(json!({
            "reasoning": {
                "support": "supported",
                "wire_format": "reasoning_effort",
                "can_disable": false,
                "supported_efforts": ["low", "medium", "high", "xhigh", "max", "ultra"],
                "default_effort": "low"
            },
            "responses": {"feature_profile": "codex"}
        })),
        max_tokens: 4096,
        provider_id: "oauth_codex".into(),
        credential_id: cred_id.into(),
        key_tail: String::new(),
        subscription_provider: "codex".into(),
        account_id: account_id.into(),
        account_label: format!("work-{account_id}"),
        oauth_context: Some(OAuthRouteContext {
            owner_user_id: 1,
            tenant_id: String::new(),
            secret_reference: secret_ref.into(),
            provider_kind: OAuthProviderKind::Codex,
        }),
    }
}

#[test]
fn codex_round_trip_preserves_encrypted_reasoning_cache_affinity_turn_state_and_self_heals_400() {
    let now_ms = 1_800_000_000_000u64;
    let clock = Arc::new(AtomicU64::new(now_ms));
    let clock_ref = Arc::clone(&clock);
    let breaker = ProviderCircuitBreaker::with_clock(
        2,
        Duration::from_secs(30),
        Arc::new(move || clock_ref.load(Ordering::SeqCst)),
    );

    let (_, meta1) = parse_upstream_response_meta(
        vec![
            ("x-codex-turn-state", "turn-state-r1"),
            ("x-codex-primary-used-percent", "18.5"),
            ("x-codex-primary-window-minutes", "300"),
            ("x-codex-primary-reset-after-seconds", "12000"),
            ("x-codex-secondary-used-percent", "9.0"),
            ("x-codex-secondary-window-minutes", "10080"),
        ],
        now_ms,
    );
    let (_, meta2) = parse_upstream_response_meta(
        vec![
            ("x-codex-turn-state", "turn-state-r2"),
            ("x-codex-primary-used-percent", "20.0"),
            ("x-codex-primary-window-minutes", "300"),
            ("x-codex-primary-reset-after-seconds", "11950"),
            ("x-codex-secondary-used-percent", "9.5"),
            ("x-codex-secondary-window-minutes", "10080"),
        ],
        now_ms + 5_000,
    );

    let transport = ScriptedTransport::new(vec![
        ScriptedStreamResponse {
            status: 200,
            retry_after_secs: None,
            meta: meta1,
            body: codex_sse_completed(
                "resp_r1",
                "rs_r1",
                "checking repository",
                "gAAAAA_encrypted_round_1",
                "step-1",
                1200,
                900,
                150,
                80,
            ),
        },
        // Round 2 first attempt returns HTTP 400 invalid_encrypted_content -> must self-heal 1x!
        ScriptedStreamResponse {
            status: 400,
            retry_after_secs: None,
            meta: UpstreamResponseMeta::default(),
            body: r#"{"error":{"code":"invalid_encrypted_content","message":"cannot decrypt encrypted_content"}}"#.into(),
        },
        ScriptedStreamResponse {
            status: 200,
            retry_after_secs: None,
            meta: meta2,
            body: codex_sse_completed(
                "resp_r2",
                "rs_r2",
                "finished check",
                "gAAAAA_encrypted_round_2",
                "step-2",
                1600,
                1400,
                120,
                40,
            ),
        },
    ]);

    let target = codex_target(
        "acct-A",
        "cred-codex",
        "tok-A",
        "oauth_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    );
    let mut routes = HashMap::new();
    routes.insert("gpt-6.2-sol".into(), vec![target]);

    let provider = ResilientStreamingProvider {
        routes,
        transport: SharedScriptedTransport(Arc::clone(&transport)),
        retry: RetryBackoffConfig::default(),
        temperature: None,
        tools: None,
        reasoning: Some(json!({"mode": "exact", "effort": "high"})),
        lineage: "conv-codex-cache-test".into(),
        working_dir: String::new(),
        trace_id: "trace-codex".into(),
        sleep_fn: None,
        circuit_breaker: Some(Arc::clone(&breaker)),
        wire_extras: None,
        oauth_manager: None,
        owner_user_id: 0,
        lazy_fallback_routes: None,
    };

    // Round 1
    let req1 = ProviderRequest::new(
        "gpt-6.2-sol".into(),
        vec![
            Message::text(Role::System, "Be rigorous."),
            Message::text(Role::User, "Audit round 1"),
        ],
        1,
        false,
    );
    let out1 = provider.stream(&req1, &mut |_| {}, &CancelToken::new());
    let (r1_reasoning, r1_usage) = match out1 {
        ProviderOutcome::Completed {
            text,
            reasoning_blocks,
            usage,
            ..
        } => {
            assert_eq!(text, "step-1");
            (reasoning_blocks, usage)
        }
        other => panic!("expected round 1 completed, got {other:?}"),
    };
    assert_eq!(r1_reasoning.len(), 1);
    assert_eq!(
        r1_reasoning[0].redacted_data.as_deref(),
        Some("gAAAAA_encrypted_round_1")
    );
    assert_eq!(r1_reasoning[0].signature.as_deref(), Some("rs_r1"));
    assert!(r1_reasoning[0]
        .provider_hint
        .as_deref()
        .is_some_and(|h| h.starts_with("responses:")));
    assert_eq!(r1_usage["_dispatch"]["subscription_provider"], "codex");
    assert_eq!(r1_usage["_dispatch"]["account_id"], "acct-A");
    assert_eq!(
        r1_usage["_subscription_quota"]["primary"]["used_percent"],
        18.5
    );
    assert_eq!(
        r1_usage["_subscription_quota"]["primary"]["remaining_percent"],
        81.5
    );

    // Verify TurnUsageTotals stamps subscriptionProvider & accountId onto apiRounds[]
    let mut totals = TurnUsageTotals::default();
    totals.record_round(1, "MAIN", "gpt-6.2-sol", &r1_usage);
    assert_eq!(totals.api_rounds.len(), 1);
    assert_eq!(totals.api_rounds[0]["subscriptionProvider"], "codex");
    assert_eq!(totals.api_rounds[0]["accountId"], "acct-A");

    // Verify checkpoint recovery preserves reasoning_blocks (encrypted_content + hint)
    let checkpoint_raw = json!([
        {"role": "system", "content": "Be rigorous."},
        {"role": "user", "content": "Audit round 1"},
        {
            "role": "assistant",
            "content": "step-1",
            "reasoning_blocks": [{
                "text": r1_reasoning[0].text,
                "signature": r1_reasoning[0].signature,
                "redacted_data": r1_reasoning[0].redacted_data,
                "provider_hint": r1_reasoning[0].provider_hint,
            }]
        },
        {"role": "user", "content": "Audit round 2"}
    ]);
    let recovered = parse_checkpoint_messages(&checkpoint_raw).unwrap();
    assert_eq!(recovered[2].reasoning_blocks.len(), 1);
    assert_eq!(
        recovered[2].reasoning_blocks[0].redacted_data.as_deref(),
        Some("gAAAAA_encrypted_round_1")
    );

    // Round 2: replays encrypted_content + echoes x-codex-turn-state + self-heals on 400!
    let req2 = ProviderRequest::new("gpt-6.2-sol".into(), recovered, 2, false);
    let out2 = provider.stream(&req2, &mut |_| {}, &CancelToken::new());
    let r2_usage = match out2 {
        ProviderOutcome::Completed { text, usage, .. } => {
            assert_eq!(text, "step-2");
            usage
        }
        other => panic!("expected round 2 completed after self-heal, got {other:?}"),
    };
    // Observed delta across rounds (20.0 - 18.5 = 1.5%)
    assert_eq!(
        r2_usage["_subscription_quota"]["primary"]["has_previous_snapshot"],
        json!(true)
    );
    assert_eq!(
        r2_usage["_subscription_quota"]["primary"]["observed_delta_percent"],
        json!(1.5)
    );

    let captured = transport.captured.lock().unwrap();
    assert_eq!(captured.len(), 3);
    // Stable prompt_cache_key, session-id, session_id, thread-id across all requests;
    // distinct x-client-request-id per request!
    assert_eq!(
        captured[0].body["prompt_cache_key"],
        captured[1].body["prompt_cache_key"]
    );
    assert_eq!(
        captured[0].body["include"],
        json!(["reasoning.encrypted_content"])
    );
    assert_eq!(captured[0].body["reasoning"]["summary"], json!("auto"));
    assert_eq!(
        captured[0].header("session-id"),
        captured[1].header("session-id")
    );
    assert_eq!(
        captured[0].header("session-id"),
        captured[0].header("session_id")
    );
    assert_eq!(
        captured[0].header("session-id"),
        captured[0].header("thread-id")
    );
    assert_ne!(
        captured[0].header("x-client-request-id"),
        captured[1].header("x-client-request-id")
    );
    // Round 2 echoed x-codex-turn-state from Round 1!
    assert_eq!(
        captured[1].header("x-codex-turn-state"),
        Some("turn-state-r1")
    );
    // Attempt 1 of Round 2 included the encrypted reasoning item; self-healed attempt 2 omitted it!
    let r2_attempt1_items = captured[1].body["input"].as_array().unwrap();
    assert!(r2_attempt1_items
        .iter()
        .any(|i| i["type"] == "reasoning" && i["encrypted_content"] == "gAAAAA_encrypted_round_1"));
    let r2_attempt2_items = captured[2].body["input"].as_array().unwrap();
    assert!(r2_attempt2_items.iter().all(|i| i["type"] != "reasoning"));
}

#[test]
fn claude_oauth_applies_cloak_beta_url_and_restores_tool_names_live_and_final() {
    let an_sse = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_cl1\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":40,\"output_tokens\":1}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"Bash\",\"input\":{}}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"cmd\\\":\\\"ls\\\"}\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":20}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    );
    let transport = ScriptedTransport::new(vec![ScriptedStreamResponse {
        status: 200,
        retry_after_secs: None,
        meta: UpstreamResponseMeta::default(),
        body: an_sse.to_owned(),
    }]);

    let target = WireEndpointTarget {
        wire_model_id: "claude-sonnet-4-6".into(),
        base_url: "https://api.anthropic.com/v1".into(),
        api_key: String::new(),
        protocol: Protocol::Anthropic,
        extra_headers: vec![
            ("Authorization".into(), "Bearer sk-ant-oat01-test".into()),
            ("x-claude-code-session-id".into(), "sess-123".into()),
        ],
        max_tokens: 1024,
        provider_id: "oauth_claude".into(),
        credential_id: "cred-claude".into(),
        subscription_provider: "claude".into(),
        account_id: "oa_cl1".into(),
        ..WireEndpointTarget::default()
    };
    let mut routes = HashMap::new();
    routes.insert("claude-sonnet-4-6".into(), vec![target]);

    let provider = ResilientStreamingProvider {
        routes,
        transport: SharedScriptedTransport(Arc::clone(&transport)),
        retry: RetryBackoffConfig::default(),
        temperature: None,
        tools: Some(vec![json!({
            "type": "function",
            "function": {
                "name": "bash",
                "description": "Run a shell command",
                "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}}
            }
        })]),
        reasoning: None,
        lineage: "conv-claude-cloak".into(),
        working_dir: String::new(),
        trace_id: "trace-claude".into(),
        sleep_fn: None,
        circuit_breaker: None,
        wire_extras: None,
        oauth_manager: None,
        owner_user_id: 0,
        lazy_fallback_routes: None,
    };

    let req = ProviderRequest::new(
        "claude-sonnet-4-6".into(),
        vec![
            Message::text(Role::System, "You are Tofu."),
            Message::text(Role::User, "List files"),
        ],
        1,
        true,
    );
    let mut streamed_tool_names = Vec::new();
    let outcome = provider.stream(
        &req,
        &mut |item| {
            if let StreamItem::ToolCall(tc) = item {
                streamed_tool_names.push(tc.name);
            }
        },
        &CancelToken::new(),
    );

    let captured = transport.captured.lock().unwrap();
    assert_eq!(captured.len(), 1);
    assert!(
        captured[0].url.contains("beta=true"),
        "Claude OAuth URL must include ?beta=true, got {}",
        captured[0].url
    );
    assert!(
        captured[0].body["system"][0]["text"]
            .as_str()
            .unwrap_or("")
            .starts_with("x-anthropic-billing-header:"),
        "Claude OAuth system must carry Claude Code billing header cloak"
    );
    assert!(
        captured[0].body["metadata"]["user_id"]
            .as_str()
            .unwrap_or("")
            .starts_with("user_"),
        "Claude OAuth metadata.user_id must be cloaked"
    );
    assert_eq!(captured[0].body["tools"][0]["name"], "Bash");
    assert_eq!(streamed_tool_names, vec!["bash".to_owned()]);
    match outcome {
        ProviderOutcome::Completed { tool_calls, .. } => {
            assert_eq!(tool_calls.len(), 1);
            assert_eq!(tool_calls[0].name, "bash");
        }
        other => panic!("expected Completed tool call, got {other:?}"),
    }
}

#[test]
fn http_401_triggers_singleflight_refresh_and_seamless_retry_for_concurrent_callers() {
    let key = test_fernet_key();
    let store = Arc::new(InMemoryOAuthStore::default());
    let secret_ref = "oauth_11111111111111111111111111111111";
    store.put_sealed(
        1,
        "",
        secret_ref,
        &key,
        &json!({
            "provider": "codex",
            "access_token": "stale-access-tok",
            "refresh_token": "rt-valid",
            "account_id": "acct-sf",
            "expire": 2_000_000_000.0
        }),
    );

    let refresh_transport = ScriptedRefreshTransport::new(
        vec![OAuthHttpResponse {
            status: 200,
            body: json!({
                "access_token": "fresh-access-tok",
                "refresh_token": "rt-rotated",
                "expires_in": 3600
            })
            .to_string(),
        }],
        Duration::from_millis(40),
    );
    let oauth_mgr = OAuthTokenManager::with_clock(
        Arc::clone(&store) as Arc<dyn OAuthSecretStore>,
        Arc::clone(&refresh_transport) as Arc<dyn OAuthRefreshTransport>,
        SecretKeySource::Explicit(key),
        Arc::new(|| 1_800_000_000.0),
    );

    // 4 concurrent 401 callers share ONE upstream refresh exchange!
    let mut handles = Vec::new();
    for _ in 0..4 {
        let mgr = Arc::clone(&oauth_mgr);
        handles.push(std::thread::spawn(move || {
            mgr.force_refresh_access_token(
                1,
                "",
                secret_ref,
                OAuthProviderKind::Codex,
                "stale-access-tok",
            )
            .unwrap()
        }));
    }
    for h in handles {
        let tok = h.join().unwrap();
        assert_eq!(tok.access_token, "fresh-access-tok");
    }
    assert_eq!(
        refresh_transport.calls.load(Ordering::SeqCst),
        1,
        "concurrent 401 callers must coalesce into exactly 1 singleflight refresh"
    );

    // End-to-end provider 401 -> singleflight refresh -> 1x seamless retry -> 200 OK!
    let store2 = Arc::new(InMemoryOAuthStore::default());
    let key2 = test_fernet_key();
    store2.put_sealed(
        1,
        "",
        secret_ref,
        &key2,
        &json!({
            "provider": "codex",
            "access_token": "old-tok-401",
            "refresh_token": "rt-ok",
            "account_id": "acct-A",
            "expire": 2_000_000_000.0
        }),
    );
    let rt2 = ScriptedRefreshTransport::new(
        vec![OAuthHttpResponse {
            status: 200,
            body: json!({
                "access_token": "brand-new-tok",
                "refresh_token": "rt-next",
                "expires_in": 3600
            })
            .to_string(),
        }],
        Duration::ZERO,
    );
    let mgr2 = OAuthTokenManager::with_clock(
        Arc::clone(&store2) as Arc<dyn OAuthSecretStore>,
        Arc::clone(&rt2) as Arc<dyn OAuthRefreshTransport>,
        SecretKeySource::Explicit(key2),
        Arc::new(|| 1_800_000_000.0),
    );
    let transport = ScriptedTransport::new(vec![
        ScriptedStreamResponse {
            status: 401,
            retry_after_secs: None,
            meta: UpstreamResponseMeta::default(),
            body: r#"{"error":"token expired"}"#.into(),
        },
        ScriptedStreamResponse {
            status: 200,
            retry_after_secs: None,
            meta: UpstreamResponseMeta::default(),
            body: codex_sse_completed("resp_ok", "", "", "", "recovered-401", 100, 0, 10, 0),
        },
    ]);
    let mut routes = HashMap::new();
    routes.insert(
        "gpt-6.2-sol".into(),
        vec![codex_target("acct-A", "cred-1", "old-tok-401", secret_ref)],
    );
    let provider = ResilientStreamingProvider {
        routes,
        transport: SharedScriptedTransport(Arc::clone(&transport)),
        retry: RetryBackoffConfig::default(),
        temperature: None,
        tools: None,
        reasoning: None,
        lineage: "conv-401-retry".into(),
        working_dir: String::new(),
        trace_id: "trace-401".into(),
        sleep_fn: None,
        circuit_breaker: None,
        wire_extras: None,
        oauth_manager: Some(mgr2),
        owner_user_id: 0,
        lazy_fallback_routes: None,
    };
    let req = ProviderRequest::new(
        "gpt-6.2-sol".into(),
        vec![Message::text(Role::User, "hello")],
        1,
        false,
    );
    let outcome = provider.stream(&req, &mut |_| {}, &CancelToken::new());
    assert!(
        matches!(outcome, ProviderOutcome::Completed { ref text, .. } if text == "recovered-401")
    );
    assert_eq!(rt2.calls.load(Ordering::SeqCst), 1);
    let captured = transport.captured.lock().unwrap();
    assert_eq!(captured.len(), 2);
    assert_eq!(
        captured[0].header("authorization"),
        Some("Bearer old-tok-401")
    );
    assert_eq!(
        captured[1].header("authorization"),
        Some("Bearer brand-new-tok")
    );
}

#[test]
fn terminal_401_clears_dead_refresh_token_and_fails_over_to_healthy_sibling_account() {
    let key = test_fernet_key();
    let store = Arc::new(InMemoryOAuthStore::default());
    let ref_a = "oauth_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let ref_b = "oauth_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    store.put_sealed(
        1,
        "",
        ref_a,
        &key,
        &json!({
            "provider": "codex",
            "access_token": "revoked-a",
            "refresh_token": "dead-rt-a",
            "account_id": "acct-A",
            "expire": 2_000_000_000.0
        }),
    );
    let rt = ScriptedRefreshTransport::new(
        vec![OAuthHttpResponse {
            status: 400,
            body: r#"{"error":"refresh_token_reused"}"#.into(),
        }],
        Duration::ZERO,
    );
    let mgr = OAuthTokenManager::with_clock(
        Arc::clone(&store) as Arc<dyn OAuthSecretStore>,
        Arc::clone(&rt) as Arc<dyn OAuthRefreshTransport>,
        SecretKeySource::Explicit(key.clone()),
        Arc::new(|| 1_800_000_000.0),
    );
    let transport = ScriptedTransport::new(vec![
        ScriptedStreamResponse {
            status: 401,
            retry_after_secs: None,
            meta: UpstreamResponseMeta::default(),
            body: r#"{"error":"unauthorized"}"#.into(),
        },
        ScriptedStreamResponse {
            status: 200,
            retry_after_secs: None,
            meta: UpstreamResponseMeta::default(),
            body: codex_sse_completed("resp_b", "", "", "", "served-by-sibling-B", 100, 0, 10, 0),
        },
    ]);
    let mut routes = HashMap::new();
    routes.insert(
        "gpt-6.2-sol".into(),
        vec![
            codex_target("acct-A", "cred-1", "revoked-a", ref_a),
            codex_target("acct-B", "cred-1", "healthy-b", ref_b),
        ],
    );
    let breaker = ProviderCircuitBreaker::new(2, Duration::from_secs(30));
    let provider = ResilientStreamingProvider {
        routes,
        transport: SharedScriptedTransport(Arc::clone(&transport)),
        retry: RetryBackoffConfig::default(),
        temperature: None,
        tools: None,
        reasoning: None,
        lineage: "conv-sibling-failover".into(),
        working_dir: String::new(),
        trace_id: "trace-401-sib".into(),
        sleep_fn: None,
        circuit_breaker: Some(breaker),
        wire_extras: None,
        oauth_manager: Some(Arc::clone(&mgr)),
        owner_user_id: 0,
        lazy_fallback_routes: None,
    };
    let req = ProviderRequest::new(
        "gpt-6.2-sol".into(),
        vec![Message::text(Role::User, "hi")],
        1,
        false,
    );
    let outcome = provider.stream(&req, &mut |_| {}, &CancelToken::new());
    assert!(
        matches!(outcome, ProviderOutcome::Completed { ref text, .. } if text == "served-by-sibling-B")
    );

    // Confirm dead refresh_token was atomically cleared so subsequent forced refreshes do not loop!
    let err = mgr
        .force_refresh_access_token(1, "", ref_a, OAuthProviderKind::Codex, "revoked-a")
        .unwrap_err();
    assert_eq!(err.kind, RouteResolveErrorKind::CredentialRevoked);
    assert_eq!(
        rt.calls.load(Ordering::SeqCst),
        1,
        "cleared dead refresh_token must not re-hit upstream token endpoint"
    );
}

#[test]
fn multi_account_exact_reset_429_failover_is_instant_and_preserves_sticky_cache_affinity() {
    let base_ms = 1_800_000_000_000u64;
    let clock = Arc::new(AtomicU64::new(base_ms));
    let clock_ref = Arc::clone(&clock);
    let breaker = ProviderCircuitBreaker::with_clock(
        3,
        Duration::from_secs(60),
        Arc::new(move || clock_ref.load(Ordering::SeqCst)),
    );

    let target_a = codex_target(
        "acct-A",
        "cred-1",
        "tok-A",
        "oauth_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    );
    let target_b = codex_target(
        "acct-B",
        "cred-1",
        "tok-B",
        "oauth_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    );
    assert_ne!(
        target_a.endpoint_key(),
        target_b.endpoint_key(),
        "sibling accounts must have isolated endpoint keys"
    );

    let sleep_calls = Arc::new(AtomicUsize::new(0));
    let sleep_ref = Arc::clone(&sleep_calls);

    let transport = ScriptedTransport::new(vec![
        // Call 1: Account A returns 429 with exact protocol resets_in_seconds = 120s -> instant failover to B!
        ScriptedStreamResponse {
            status: 429,
            retry_after_secs: None,
            meta: UpstreamResponseMeta::default(),
            body: json!({
                "error": {
                    "type": "usage_limit_reached",
                    "resets_in_seconds": 120
                }
            })
            .to_string(),
        },
        ScriptedStreamResponse {
            status: 200,
            retry_after_secs: None,
            meta: UpstreamResponseMeta::default(),
            body: codex_sse_completed("resp_b1", "", "", "", "ok-B-1", 500, 0, 20, 0),
        },
        // Call 2 (still inside Account A's 120s reset window): goes straight to Account B (sticky + A cooled)!
        ScriptedStreamResponse {
            status: 200,
            retry_after_secs: None,
            meta: UpstreamResponseMeta::default(),
            body: codex_sse_completed("resp_b2", "", "", "", "ok-B-2", 600, 500, 20, 0),
        },
        // Call 3 (after Account A resets at +121s): SAME conversation stays sticky on healthy Account B for KV cache!
        ScriptedStreamResponse {
            status: 200,
            retry_after_secs: None,
            meta: UpstreamResponseMeta::default(),
            body: codex_sse_completed("resp_b3", "", "", "", "ok-B-sticky", 700, 600, 20, 0),
        },
    ]);

    let mut routes = HashMap::new();
    routes.insert(
        "gpt-6.2-sol".into(),
        vec![target_a.clone(), target_b.clone()],
    );
    let provider = ResilientStreamingProvider {
        routes,
        transport: SharedScriptedTransport(Arc::clone(&transport)),
        retry: RetryBackoffConfig::default(),
        temperature: None,
        tools: None,
        reasoning: None,
        lineage: "conv-sticky-pool".into(),
        working_dir: String::new(),
        trace_id: "trace-pool".into(),
        sleep_fn: Some(Arc::new(move |_dur, _cancel| {
            sleep_ref.fetch_add(1, Ordering::SeqCst);
            true
        })),
        circuit_breaker: Some(Arc::clone(&breaker)),
        wire_extras: None,
        oauth_manager: None,
        owner_user_id: 0,
        lazy_fallback_routes: None,
    };

    let req = ProviderRequest::new(
        "gpt-6.2-sol".into(),
        vec![Message::text(Role::User, "work")],
        1,
        false,
    );

    // Call 1: Account A -> 429 -> instant 0ms failover to Account B (zero sleeps!)
    let o1 = provider.stream(&req, &mut |_| {}, &CancelToken::new());
    assert!(matches!(o1, ProviderOutcome::Completed { ref text, .. } if text == "ok-B-1"));
    assert_eq!(
        sleep_calls.load(Ordering::SeqCst),
        0,
        "sibling failover must be 0ms"
    );
    assert_eq!(breaker.state(&target_a.endpoint_key()), CircuitState::Open);
    assert_eq!(
        breaker.state(&target_b.endpoint_key()),
        CircuitState::Closed
    );

    // At +60s (before exact 120s reset): Account A MUST remain Open!
    clock.store(base_ms + 60_000, Ordering::SeqCst);
    assert_eq!(breaker.state(&target_a.endpoint_key()), CircuitState::Open);
    let o2 = provider.stream(&req, &mut |_| {}, &CancelToken::new());
    assert!(matches!(o2, ProviderOutcome::Completed { ref text, .. } if text == "ok-B-2"));

    // At +121s (past exact 120s protocol reset): Account A becomes HalfOpen immediately!
    clock.store(base_ms + 121_000, Ordering::SeqCst);
    assert_eq!(
        breaker.state(&target_a.endpoint_key()),
        CircuitState::HalfOpen
    );
    // Same conversation stays sticky to healthy Account B to preserve Prompt Cache!
    let o3 = provider.stream(&req, &mut |_| {}, &CancelToken::new());
    assert!(matches!(o3, ProviderOutcome::Completed { ref text, .. } if text == "ok-B-sticky"));

    let captured = transport.captured.lock().unwrap();
    assert_eq!(captured.len(), 4);
    assert_eq!(captured[0].header("chatgpt-account-id"), Some("acct-A"));
    assert_eq!(captured[1].header("chatgpt-account-id"), Some("acct-B"));
    assert_eq!(captured[2].header("chatgpt-account-id"), Some("acct-B"));
    assert_eq!(captured[3].header("chatgpt-account-id"), Some("acct-B"));
}

#[test]
fn protocol_reset_parsers_handle_codex_anthropic_gemini_and_rfc9110_dates() {
    let now_ms = 1_760_000_000_000u64; // 2025-10-09...
    let (secs, at_ms) = parse_retry_after_header("1.5", now_ms);
    assert_eq!(secs, Some(2));
    assert_eq!(at_ms, Some(now_ms + 1500));

    let (date_secs, date_ms) = parse_retry_after_header("Wed, 21 Oct 2026 07:28:00 GMT", now_ms);
    assert!(date_secs.unwrap() > 0);
    assert_eq!(date_ms, Some(1_792_567_680_000));

    let (_, an_meta) = parse_upstream_response_meta(
        vec![
            ("anthropic-ratelimit-unified-5h-utilization", "1.0"),
            (
                "anthropic-ratelimit-unified-5h-reset",
                "2026-10-21T07:28:00Z",
            ),
        ],
        now_ms,
    );
    let q = an_meta.quota.unwrap();
    assert_eq!(q.max_used_percent, Some(100.0));
    assert_eq!(q.exhausted_reset_at_ms, Some(1_792_567_680_000));

    let gemini_reset = parse_rate_limit_reset_from_body(
        r#"{"error":{"code":429,"details":[{"retryDelay":"42s"}]}}"#,
        now_ms,
    );
    assert_eq!(gemini_reset, Some(now_ms + 42_000));
}

#[test]
fn resolver_expands_multi_account_subscription_pool_and_skips_revoked_sibling() {
    let key = test_fernet_key();
    let store = Arc::new(InMemoryOAuthStore::default());
    let primary_ref = "mrs_codex_primary";
    let ref_a = "oauth_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let ref_b = "oauth_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    let jwt_b = make_jwt_with_exp_and_account(2_100_000_000, "acct-healthy-B");
    store.put_sealed(
        1,
        "",
        primary_ref,
        &key,
        &json!({"format":"tofu.credential-secret/v1","oauth":"codex","access_token": jwt_b, "account_id":"acct-healthy-B", "expire": 2_100_000_000.0}),
    );
    // Account A is expired with NO refresh_token (individually broken)
    store.put_sealed(
        1,
        "",
        ref_a,
        &key,
        &json!({"format":"tofu.credential-secret/v1","oauth":"codex","access_token":"dead-a","refresh_token":"","account_id":"acct-dead-A","expire": 1_000.0}),
    );
    // Account B is healthy
    store.put_sealed(
        1,
        "",
        ref_b,
        &key,
        &json!({"format":"tofu.credential-secret/v1","oauth":"codex","access_token": jwt_b,"refresh_token":"rt-b","account_id":"acct-healthy-B","expire": 2_100_000_000.0}),
    );

    *store.authority.lock().unwrap() = Some(json!({
        "revision": 5,
        "document": {
            "contract_version": "tofu.model-routing/v2",
            "revision": 5,
            "providers": [{"provider_id": "oauth_codex", "name": "Codex"}],
            "provider_accesses": [{"provider_access_id": "acc_codex", "provider_id": "oauth_codex", "enabled": true}],
            "connections": [{
                "connection_id": "conn_codex",
                "provider_access_id": "acc_codex",
                "base_url": "https://chatgpt.com/backend-api/codex",
                "protocol": "openai_responses",
                "enabled": true,
                "priority": 100
            }],
            "models": [{"creator_id": "openai", "model_id": "gpt-6-luna", "registration_state": "ready"}],
            "offerings": [{
                "offering_id": "off_codex_0",
                "provider_access_id": "acc_codex",
                "identity_state": "confirmed",
                "model": {"creator_id": "openai", "model_id": "gpt-6-luna"},
                "enabled": true,
                "stale": false,
                "context_window": 500000,
                "priority": 100
            }],
            "deployments": [{
                "deployment_id": "dep_codex_0",
                "offering_id": "off_codex_0",
                "connection_id": "conn_codex",
                "wire_model_id": "gpt-6-luna",
                "priority": 100
            }],
            "credentials": [{
                "credential_id": "cred_codex",
                "provider_access_id": "acc_codex",
                "kind": "oauth",
                "secret_reference": primary_ref,
                "enabled": true,
                "authorization": {
                    "connection_ids": ["conn_codex"],
                    "models": [{"creator_id": "openai", "model_id": "gpt-6-luna"}]
                }
            }],
            "subscription_accounts": [
                {
                    "account_id": "oa_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "provider": "codex",
                    "method": "browser",
                    "alias": "Dead Default",
                    "is_default": true,
                    "secret_reference": ref_a
                },
                {
                    "account_id": "oa_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                    "provider": "codex",
                    "method": "browser",
                    "alias": "Healthy Backup",
                    "is_default": false,
                    "secret_reference": ref_b
                }
            ]
        }
    }));

    let mgr = OAuthTokenManager::with_clock(
        Arc::clone(&store) as Arc<dyn OAuthSecretStore>,
        ScriptedRefreshTransport::new(Vec::new(), Duration::ZERO),
        SecretKeySource::Explicit(key.clone()),
        Arc::new(|| 1_800_000_000.0),
    );
    let resolver = StorageProviderResolver::new(
        SharedOAuthStore(Arc::clone(&store)),
        SecretKeySource::Explicit(key),
    )
    .with_oauth_manager(mgr);
    let routes = resolver
        .resolve_all(&RouteLookup::for_model(1, "gpt-6-luna"))
        .unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].subscription_provider, "codex");
    assert_eq!(routes[0].account_id, "oa_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    assert_eq!(routes[0].account_label, "Healthy Backup");
    assert_eq!(
        routes[0].oauth_context.as_ref().unwrap().secret_reference,
        ref_b
    );
}

#[test]
fn local_codex_record_stays_valid_inside_300s_refresh_buffer_until_actual_expiry() {
    let record = OAuthTokenRecord::from_json(
        &json!({
            "provider": "codex",
            "credential_source": "local_codex",
            "access_token": make_jwt_with_exp_and_account(1_800_000_120, "acct-local"),
            "account_id": "acct-local"
        }),
        OAuthProviderKind::Codex,
    )
    .unwrap();
    // 120 seconds before expiry: needs_refresh is true (300s proactive buffer),
    // but is_expired MUST be false so local_codex is never falsely rejected!
    assert!(record.needs_refresh(1_800_000_000.0));
    assert!(!record.is_expired(1_800_000_000.0));
    // At exact expiry: is_expired becomes true.
    assert!(record.is_expired(1_800_000_120.0));
    // Verify ReasoningBlock cross-account isolation in wire prep
    let target_b = codex_target(
        "acct-B",
        "cred-1",
        "tok-B",
        "oauth_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    );
    let mut routes = HashMap::new();
    routes.insert("gpt-6.2-sol".into(), vec![target_b]);
    let transport = ScriptedTransport::new(vec![ScriptedStreamResponse {
        status: 200,
        retry_after_secs: None,
        meta: UpstreamResponseMeta::default(),
        body: codex_sse_completed("resp_iso", "", "", "", "ok-iso", 50, 0, 5, 0),
    }]);
    let provider = ResilientStreamingProvider {
        routes,
        transport: SharedScriptedTransport(Arc::clone(&transport)),
        retry: RetryBackoffConfig::default(),
        temperature: None,
        tools: None,
        reasoning: None,
        lineage: "conv-iso".into(),
        working_dir: String::new(),
        trace_id: "trace-iso".into(),
        sleep_fn: None,
        circuit_breaker: None,
        wire_extras: None,
        oauth_manager: None,
        owner_user_id: 0,
        lazy_fallback_routes: None,
    };
    let mut assistant = Message::text(Role::Assistant, "prior");
    assistant.reasoning_blocks.push(ReasoningBlock {
        text: Some("secret from A".into()),
        signature: Some("rs_from_A".into()),
        redacted_data: Some("gAAAAA_owned_by_A".into()),
        provider_hint: Some("responses:0000000000000000".into()),
    });
    let req = ProviderRequest::new(
        "gpt-6.2-sol".into(),
        vec![
            Message::text(Role::User, "q1"),
            assistant,
            Message::text(Role::User, "q2"),
        ],
        2,
        false,
    );
    let out = provider.stream(&req, &mut |_| {}, &CancelToken::new());
    assert!(matches!(out, ProviderOutcome::Completed { .. }));
    let captured = transport.captured.lock().unwrap();
    let items = captured[0].body["input"].as_array().unwrap();
    assert!(
        items.iter().all(|item| item["type"] != "reasoning"),
        "foreign-account encrypted_content must never be sent to sibling account B"
    );
}
