//! Unified execution-side `SupplyBroker` & reusable `FailoverProviderPort`.
//!
//! Shared across all non-session LLM execution paths (Swarm subagents,
//! background Compaction summarizers, Headless CLI runs) AND dynamic
//! startup / External-CLI failover resolution in `tofu-engine serve`,
//! backed by the single [`SupplyHealthAuthority`] and [`OAuthTokenManager`].

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::Value;
use tofu_model_routing::resilience::{
    classify_supply_signal, ObservationSource, RawFailureSignal, RouteIdentity,
    SupplyHealthAuthority,
};

use super::cancel::CancelToken;
use super::ports::{ProviderPort, ProviderRequest, StreamItem};
use super::provider_routing::{ProviderDialect, RouteLookup, StorageProviderResolver};
use super::provider_wire::{CircuitState, ProviderCircuitBreaker, WireEndpointTarget};
use super::types::{Message, ProviderOutcome};

/// Reusable [`ProviderPort`] wrapper adding cross-model automatic failover on
/// top of any underlying multi-source provider (e.g. `ResilientStreamingProvider`).
///
/// Used by Swarm subagents, Compaction summarizers, and Headless execution so
/// every path gets the same multi-account + cross-model resilience without
/// duplicating retry/failover state machines.
pub struct FailoverProviderPort<P> {
    pub inner: P,
    pub fallback_models: Vec<String>,
    pub circuit_breaker: Option<Arc<ProviderCircuitBreaker>>,
    pub owner_user_id: u64,
}

impl<P: ProviderPort> FailoverProviderPort<P> {
    pub fn new(
        inner: P,
        fallback_models: Vec<String>,
        circuit_breaker: Option<Arc<ProviderCircuitBreaker>>,
        owner_user_id: u64,
    ) -> Self {
        Self {
            inner,
            fallback_models,
            circuit_breaker,
            owner_user_id,
        }
    }

    fn is_failover_eligible(outcome: &ProviderOutcome) -> bool {
        match outcome {
            ProviderOutcome::Dropped {
                partial_text,
                detail,
            } => {
                // Never replay or fail over to another model when upstream
                // delivery is unknown (body already sent, no response head) or
                // partial output already streamed — mirrors main-Turn safety.
                partial_text.is_empty() && !super::provider_wire::is_delivery_unknown_detail(detail)
            }
            ProviderOutcome::RouteUnavailable { .. } => true,
            ProviderOutcome::Internal { detail }
                if super::provider_wire::is_route_contract_incompatibility(detail) =>
            {
                true
            }
            ProviderOutcome::HttpError { status, detail, .. } => {
                if *status == 450 {
                    return false;
                }
                let route = RouteIdentity::default();
                let verdict = classify_supply_signal(&RawFailureSignal {
                    source: ObservationSource::LiveHttp,
                    http_status: Some(*status),
                    headers: &[],
                    error_code: None,
                    body_or_detail: detail,
                    route: &route,
                    now_ms: super::serve::now_unix_ms(),
                    oauth_refresh_exhausted: false,
                });
                verdict.class.allows_cross_model_failover()
            }
            _ => false,
        }
    }
    /// Stream a request across the primary model and configured fallback models,
    /// returning both the terminal [`ProviderOutcome`] and the logical model ID
    /// that actually served the final attempt.
    pub fn stream_with_model(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> (ProviderOutcome, String) {
        let mut tried: HashSet<String> = HashSet::new();
        let mut current_req = request.clone();
        loop {
            tried.insert(current_req.model.clone());
            let mut emitted_visible = false;
            let outcome = self.inner.stream(
                &current_req,
                &mut |item| {
                    if matches!(
                        &item,
                        StreamItem::Text(t) | StreamItem::Thinking(t) if !t.is_empty()
                    ) || matches!(&item, StreamItem::ToolCall(_))
                    {
                        emitted_visible = true;
                    }
                    on_item(item);
                },
                cancel,
            );
            if cancel.is_cancelled() || emitted_visible || !Self::is_failover_eligible(&outcome) {
                return (outcome, current_req.model);
            }
            let next_model = self
                .fallback_models
                .iter()
                .find(|m| !m.trim().is_empty() && !tried.contains(m.as_str()))
                .cloned();
            let Some(next) = next_model else {
                return (outcome, current_req.model);
            };
            current_req.model = next;
        }
    }
}

/// Completed result of a unified one-shot text invocation through
/// [`invoke_text_with_failover`].
#[derive(Debug, Clone)]
pub struct OneShotInvocationOutcome {
    pub text: String,
    pub usage: Value,
    pub served_model: String,
    pub failed_over: bool,
}

/// Canonical one-shot non-session text invocation entry point backed by
/// [`FailoverProviderPort`]. Reused by non-interactive research/document
/// pipelines so every unbilled LLM call gets multi-source + cross-model
/// resilience without duplicating failover loops.
pub fn invoke_text_with_failover<P: ProviderPort>(
    provider: &FailoverProviderPort<P>,
    primary_model: &str,
    messages: Vec<Message>,
    cancel: &CancelToken,
) -> Result<OneShotInvocationOutcome, ProviderOutcome> {
    let request = ProviderRequest::new(primary_model.to_owned(), messages, 1, true);
    let (outcome, served_model) = provider.stream_with_model(&request, &mut |_| {}, cancel);
    match outcome {
        ProviderOutcome::Completed { text, usage, .. } => Ok(OneShotInvocationOutcome {
            text,
            usage,
            failed_over: served_model != primary_model,
            served_model,
        }),
        other => Err(other),
    }
}

impl<P: ProviderPort> ProviderPort for FailoverProviderPort<P> {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        self.stream_with_model(request, on_item, cancel).0
    }
}

/// One resolved healthy fallback model with all of its admissible wire targets
/// and minimum known context window.
#[derive(Debug, Clone)]
pub struct ResolvedFallbackModel {
    pub model_id: String,
    pub targets: Vec<WireEndpointTarget>,
    pub context_window: Option<u64>,
    pub primary_provider_id: String,
    pub reasoning_supported: Option<bool>,
}

/// Compile and resolve the owner's healthy ranked fallback models from the
/// owner's `tofu.model-routing/v2` authority, filtering against the unified
/// [`SupplyHealthAuthority`] (via `circuit_breaker`).
///
/// Reused by:
/// - Main Turn startup failover (`bootstrap_turn.rs` when primary resolution fails),
/// - External CLI -> Native handoff (`antigravity.rs` when `nativeFallbackModel` is unset),
/// - Swarm subagent route construction (`swarm_native.rs`),
/// - Compaction summarizer overflow (`tofu-server/src/execution_host/storage.rs`).
#[allow(clippy::too_many_arguments)]
pub fn resolve_healthy_fallback_models<S: super::provider_routing::ModelRoutingStore>(
    resolver: &StorageProviderResolver<S>,
    authority_doc: &Value,
    owner_user_id: u64,
    tenant_id: &str,
    exclude_model: &str,
    deprioritize_provider: &str,
    explicit_first_model: Option<&str>,
    prefer_cheap: bool,
    required_capabilities: Vec<String>,
    default_max_tokens: u64,
    circuit_breaker: &ProviderCircuitBreaker,
) -> Vec<ResolvedFallbackModel> {
    const CHAT_EXCLUDED_CAPS: &[&str] = &[
        "audio_gen",
        "embedding",
        "image_gen",
        "reranking",
        "transcription",
        "tts",
        "video_gen",
    ];
    let now_ms = circuit_breaker.now_ms();
    let now_s = (now_ms as f64) / 1000.0;
    let authority: Arc<SupplyHealthAuthority> = circuit_breaker.authority();
    let mut routing_health = authority.to_routing_health_table(tenant_id, owner_user_id, 0, now_ms);
    if !tenant_id.trim().is_empty() {
        authority.merge_into_health_table(&mut routing_health, "", owner_user_id, 0, now_ms);
    }

    let mut out: Vec<ResolvedFallbackModel> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    if !exclude_model.trim().is_empty() {
        seen.insert(exclude_model.trim().to_owned());
    }

    let mut try_add_model = |model_id: &str| {
        let trimmed = model_id.trim();
        if trimmed.is_empty() || !seen.insert(trimmed.to_owned()) {
            return;
        }
        let lookup = RouteLookup {
            tenant_id: tenant_id.to_owned(),
            ..RouteLookup::for_model(owner_user_id, trimmed)
        };
        let Ok(resolved_list) = resolver.resolve_all(&lookup) else {
            return;
        };
        let mut targets: Vec<WireEndpointTarget> = Vec::new();
        let mut min_window: Option<u64> = None;
        for route in resolved_list {
            let win = route.context_window.filter(|&w| w > 0);
            let target = WireEndpointTarget::from_resolved(route, default_max_tokens);
            if circuit_breaker.state_for_target_for_owner(owner_user_id, &target)
                == CircuitState::Open
            {
                continue;
            }
            if let Some(w) = win {
                min_window = Some(min_window.map_or(w, |prev| prev.min(w)));
            }
            targets.push(target);
        }
        if targets.is_empty() {
            return;
        }
        if !deprioritize_provider.is_empty() {
            targets.sort_by_key(|t| usize::from(t.provider_id == deprioritize_provider));
        }
        let primary_provider_id = targets
            .first()
            .map(|t| t.provider_id.clone())
            .unwrap_or_default();
        let reasoning_supported = targets.iter().find_map(|t| {
            match t
                .inference_profile
                .as_ref()
                .and_then(|p| p.get("reasoning"))
                .and_then(|r| r.get("support"))
                .and_then(Value::as_str)
            {
                Some("supported") => Some(true),
                Some("unsupported") => Some(false),
                _ => None,
            }
        });
        out.push(ResolvedFallbackModel {
            model_id: trimmed.to_owned(),
            targets,
            context_window: min_window,
            primary_provider_id,
            reasoning_supported,
        });
    };

    if let Some(explicit) = explicit_first_model {
        try_add_model(explicit);
    }

    let Ok(compiled) =
        tofu_model_routing::selection::CompiledAuthority::from_normalized(authority_doc.clone())
    else {
        return out;
    };
    let primary_ref = compiled
        .models
        .keys()
        .find(|mref| mref.model_id == exclude_model)
        .cloned();
    let failed_sel = tofu_model_routing::domain::NativeModelSelection {
        model: primary_ref,
        provider_offering: None,
        preferred_provider_id: deprioritize_provider.to_owned(),
    };
    let opts = tofu_model_routing::traversal::CompileOptions {
        required_capabilities: if required_capabilities.is_empty() {
            vec!["text".to_owned()]
        } else {
            required_capabilities
        },
        now: now_s,
        ..Default::default()
    };
    let aa_snapshot = resolver.aa_snapshot(now_s);
    let Ok(ranked) =
        tofu_model_routing::traversal::compile_cost_optimal_fallbacks_with_intelligence(
            &compiled,
            &failed_sel,
            &opts,
            Some(&mut routing_health),
            &[],
            prefer_cheap,
            aa_snapshot.as_deref(),
        )
    else {
        return out;
    };

    for cand in ranked {
        let proto = cand
            .connection
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or("");
        if ProviderDialect::parse(proto).is_none() {
            continue;
        }
        let model_kind = cand
            .offering
            .get("model_kind")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !model_kind.is_empty() && model_kind != "chat" {
            continue;
        }
        let caps = cand
            .model
            .as_ref()
            .and_then(|m| m.get("capabilities"))
            .and_then(Value::as_array);
        let is_non_chat = caps.is_some_and(|arr| {
            let has_text = arr.iter().any(|c| c.as_str() == Some("text"));
            !has_text
                && arr
                    .iter()
                    .any(|c| c.as_str().is_some_and(|s| CHAT_EXCLUDED_CAPS.contains(&s)))
        });
        if is_non_chat {
            continue;
        }
        if let Some(mid) = cand
            .model
            .as_ref()
            .and_then(|m| m.get("model_id"))
            .and_then(Value::as_str)
        {
            try_add_model(mid);
        }
    }

    out
}

/// Merge resolved fallback models into a `routes` map and return the ordered
/// list of added fallback model IDs.
pub fn extend_routes_with_fallbacks(
    routes: &mut HashMap<String, Vec<WireEndpointTarget>>,
    fallbacks: Vec<ResolvedFallbackModel>,
) -> Vec<String> {
    let mut added = Vec::new();
    for fb in fallbacks {
        if let std::collections::hash_map::Entry::Vacant(e) = routes.entry(fb.model_id) {
            added.push(e.key().clone());
            e.insert(fb.targets);
        }
    }
    added
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::types::{Message, Role};
    use std::sync::Mutex;

    struct ScriptedFailoverProvider {
        calls: Mutex<Vec<String>>,
    }

    impl ProviderPort for ScriptedFailoverProvider {
        fn stream(
            &self,
            request: &ProviderRequest,
            on_item: &mut dyn FnMut(StreamItem),
            _cancel: &CancelToken,
        ) -> ProviderOutcome {
            self.calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(request.model.clone());
            match request.model.as_str() {
                "primary-exhausted" => ProviderOutcome::HttpError {
                    status: 429,
                    partial_text: String::new(),
                    detail:
                        r#"{"error":{"code":"insufficient_quota","message":"quota exhausted"}}"#
                            .into(),
                },
                "fallback-502" => ProviderOutcome::HttpError {
                    status: 502,
                    partial_text: String::new(),
                    detail: "Bad Gateway".into(),
                },
                "fallback-ok" => {
                    on_item(StreamItem::Text("recovered".into()));
                    ProviderOutcome::Completed {
                        text: "recovered".into(),
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: Value::Null,
                        reasoning_blocks: Vec::new(),
                    }
                }
                "primary-bad-request" => ProviderOutcome::HttpError {
                    status: 400,
                    partial_text: String::new(),
                    detail: r#"{"error":{"code":"invalid_request_error","message":"bad field"}}"#
                        .into(),
                },
                _ => ProviderOutcome::Internal {
                    detail: "unexpected model".into(),
                },
            }
        }
    }

    #[test]
    fn failover_provider_port_walks_healthy_fallbacks_and_stops_on_genuine_400() {
        let port = FailoverProviderPort::new(
            ScriptedFailoverProvider {
                calls: Mutex::new(Vec::new()),
            },
            vec!["fallback-502".into(), "fallback-ok".into()],
            None,
            7,
        );
        let req = ProviderRequest::new(
            "primary-exhausted".into(),
            vec![Message::text(Role::User, "hi")],
            1,
            false,
        );
        let out = port.stream(&req, &mut |_| {}, &CancelToken::new());
        assert!(matches!(out, ProviderOutcome::Completed { ref text, .. } if text == "recovered"));
        assert_eq!(
            *port.inner.calls.lock().unwrap(),
            vec!["primary-exhausted", "fallback-502", "fallback-ok"]
        );

        // Genuine 400 bad request must NOT hop across models.
        let bad_req = ProviderRequest::new(
            "primary-bad-request".into(),
            vec![Message::text(Role::User, "hi")],
            1,
            false,
        );
        let bad_out = port.stream(&bad_req, &mut |_| {}, &CancelToken::new());
        assert!(matches!(
            bad_out,
            ProviderOutcome::HttpError { status: 400, .. }
        ));
    }

    #[test]
    fn invoke_text_with_failover_reports_served_model_and_failover_flag() {
        let port = FailoverProviderPort::new(
            ScriptedFailoverProvider {
                calls: Mutex::new(Vec::new()),
            },
            vec!["fallback-502".into(), "fallback-ok".into()],
            None,
            7,
        );
        let recovered = invoke_text_with_failover(
            &port,
            "primary-exhausted",
            vec![Message::text(Role::User, "draft section")],
            &CancelToken::new(),
        )
        .expect("should recover on fallback-ok");
        assert_eq!(recovered.text, "recovered");
        assert_eq!(recovered.served_model, "fallback-ok");
        assert!(recovered.failed_over);

        let direct = invoke_text_with_failover(
            &port,
            "fallback-ok",
            vec![Message::text(Role::User, "draft section")],
            &CancelToken::new(),
        )
        .expect("primary healthy model succeeds directly");
        assert_eq!(direct.served_model, "fallback-ok");
        assert!(!direct.failed_over);
    }

    #[test]
    fn failover_provider_port_advances_on_route_contract_incompatibility_only() {
        struct ContractFailProvider {
            calls: Mutex<Vec<String>>,
        }
        impl ProviderPort for ContractFailProvider {
            fn stream(
                &self,
                request: &ProviderRequest,
                on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                self.calls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(request.model.clone());
                match request.model.as_str() {
                    "incompatible-model" => ProviderOutcome::Internal {
                        detail: "ReasoningContractError: unsupported_reasoning: destination reasoning support is not declared".into(),
                    },
                    "bug-model" => ProviderOutcome::Internal {
                        detail: "unsupported engine replay metadata: finish_reason=weird".into(),
                    },
                    _ => {
                        on_item(StreamItem::Text("ok".into()));
                        ProviderOutcome::Completed {
                            text: "ok".into(),
                            tool_calls: Vec::new(),
                            finish_reason: "stop".into(),
                            usage: Value::Null,
                            reasoning_blocks: Vec::new(),
                        }
                    }
                }
            }
        }

        let port = FailoverProviderPort::new(
            ContractFailProvider {
                calls: Mutex::new(Vec::new()),
            },
            vec!["healthy-model".into()],
            None,
            7,
        );
        let req = ProviderRequest::new(
            "incompatible-model".into(),
            vec![Message::text(Role::User, "hi")],
            1,
            false,
        );
        let (out, served) = port.stream_with_model(&req, &mut |_| {}, &CancelToken::new());
        assert!(matches!(out, ProviderOutcome::Completed { .. }));
        assert_eq!(served, "healthy-model");

        let bug_req = ProviderRequest::new(
            "bug-model".into(),
            vec![Message::text(Role::User, "hi")],
            1,
            false,
        );
        let (bug_out, bug_served) =
            port.stream_with_model(&bug_req, &mut |_| {}, &CancelToken::new());
        assert!(matches!(bug_out, ProviderOutcome::Internal { .. }));
        assert_eq!(bug_served, "bug-model");
    }

    #[test]
    fn failover_provider_port_never_replays_delivery_unknown_or_partial_output_drops() {
        struct DropProvider {
            calls: Mutex<Vec<String>>,
            outcome: fn(&mut dyn FnMut(StreamItem)) -> ProviderOutcome,
        }
        impl ProviderPort for DropProvider {
            fn stream(
                &self,
                request: &ProviderRequest,
                on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                self.calls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(request.model.clone());
                if request.model == "primary-model" {
                    (self.outcome)(on_item)
                } else {
                    ProviderOutcome::Completed {
                        text: "fallback-ran".into(),
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: Value::Null,
                        reasoning_blocks: Vec::new(),
                    }
                }
            }
        }

        let req = ProviderRequest::new(
            "primary-model".into(),
            vec![Message::text(Role::User, "hi")],
            1,
            false,
        );

        // 1. `delivery_unknown` MUST NOT fail over to fallback models.
        let du_port = FailoverProviderPort::new(
            DropProvider {
                calls: Mutex::new(Vec::new()),
                outcome: |_| ProviderOutcome::Dropped {
                    partial_text: String::new(),
                    detail: super::super::provider_wire::delivery_unknown_outcome_detail(
                        "h2 response head failed: unexpected EOF",
                    ),
                },
            },
            vec!["fallback-model".into()],
            None,
            7,
        );
        let (out, served) = du_port.stream_with_model(&req, &mut |_| {}, &CancelToken::new());
        assert!(matches!(out, ProviderOutcome::Dropped { .. }));
        assert_eq!(served, "primary-model");
        assert_eq!(
            du_port.inner.calls.lock().unwrap().as_slice(),
            &["primary-model".to_string()]
        );

        // 2. Partial-text midstream drop MUST NOT fail over.
        let partial_port = FailoverProviderPort::new(
            DropProvider {
                calls: Mutex::new(Vec::new()),
                outcome: |_| ProviderOutcome::Dropped {
                    partial_text: "half answer".into(),
                    detail: "midstream reset".into(),
                },
            },
            vec!["fallback-model".into()],
            None,
            7,
        );
        let (out, served) = partial_port.stream_with_model(&req, &mut |_| {}, &CancelToken::new());
        assert!(matches!(out, ProviderOutcome::Dropped { .. }));
        assert_eq!(served, "primary-model");
        assert_eq!(
            partial_port.inner.calls.lock().unwrap().as_slice(),
            &["primary-model".to_string()]
        );

        // 3. Tool-call delta already emitted MUST NOT fail over.
        let tool_port = FailoverProviderPort::new(
            DropProvider {
                calls: Mutex::new(Vec::new()),
                outcome: |on_item| {
                    on_item(StreamItem::ToolCall(crate::engine::types::ToolCall {
                        id: "call_1".into(),
                        name: "read_file".into(),
                        arguments: "{}".into(),
                    }));
                    ProviderOutcome::Dropped {
                        partial_text: String::new(),
                        detail: "stream truncated".into(),
                    }
                },
            },
            vec!["fallback-model".into()],
            None,
            7,
        );
        let (out, served) = tool_port.stream_with_model(&req, &mut |_| {}, &CancelToken::new());
        assert!(matches!(out, ProviderOutcome::Dropped { .. }));
        assert_eq!(served, "primary-model");
        assert_eq!(
            tool_port.inner.calls.lock().unwrap().as_slice(),
            &["primary-model".to_string()]
        );

        // 3b. Non-empty Thinking delta already emitted MUST NOT fail over (no duplicate thinking).
        let thinking_port = FailoverProviderPort::new(
            DropProvider {
                calls: Mutex::new(Vec::new()),
                outcome: |on_item| {
                    on_item(StreamItem::Thinking("step 1 reasoning".into()));
                    ProviderOutcome::Dropped {
                        partial_text: String::new(),
                        detail: "stream truncated mid-thinking".into(),
                    }
                },
            },
            vec!["fallback-model".into()],
            None,
            7,
        );
        let (out, served) = thinking_port.stream_with_model(&req, &mut |_| {}, &CancelToken::new());
        assert!(matches!(out, ProviderOutcome::Dropped { .. }));
        assert_eq!(served, "primary-model");
        assert_eq!(
            thinking_port.inner.calls.lock().unwrap().as_slice(),
            &["primary-model".to_string()]
        );

        // 4. Provably not-delivered drop (empty partial text, no delivery_unknown)
        //    STILL fails over cleanly to fallback-model.
        let nd_port = FailoverProviderPort::new(
            DropProvider {
                calls: Mutex::new(Vec::new()),
                outcome: |_| ProviderOutcome::Dropped {
                    partial_text: String::new(),
                    detail: "connect failed: connection refused".into(),
                },
            },
            vec!["fallback-model".into()],
            None,
            7,
        );
        let (out, served) = nd_port.stream_with_model(&req, &mut |_| {}, &CancelToken::new());
        assert!(matches!(out, ProviderOutcome::Completed { .. }));
        assert_eq!(served, "fallback-model");
        assert_eq!(
            nd_port.inner.calls.lock().unwrap().as_slice(),
            &["primary-model".to_string(), "fallback-model".to_string()]
        );
    }
}
