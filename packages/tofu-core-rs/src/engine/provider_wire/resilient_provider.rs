//! Multi-endpoint ResilientStreamingProvider with bounded transient failover and metered chat dispatch.

use super::*;

/// Multi-endpoint streaming provider adapter with bounded transient HTTP
/// 429/5xx retry and failover across ranked endpoints.
///
/// Safety invariants:
/// - Never resends or fails over after ANY text, thinking, or tool-call delta
///   has been delivered to `on_item` (zero duplicate streaming).
/// - Fails fast on non-retryable HTTP status codes (`400`, `401`, `403`, `404`,
///   `422`, `450`), content filter refusals, and cancellation.
/// - Respects `Retry-After` headers (clamped to `retry.max_backoff`) and wakes
///   immediately when `cancel` fires during backoff.
pub struct ResilientStreamingProvider<T> {
    pub routes: HashMap<String, Vec<WireEndpointTarget>>,
    pub transport: T,
    pub retry: RetryBackoffConfig,
    pub temperature: Option<f64>,
    pub tools: Option<Vec<Value>>,
    pub reasoning: Option<Value>,
    pub lineage: String,
    pub working_dir: String,
    pub trace_id: String,
    pub sleep_fn: Option<SleepHook>,
    pub circuit_breaker: Option<Arc<ProviderCircuitBreaker>>,
    /// Optional Tool Search / PTC / `tool_choice` / wire-projection fields
    /// forwarded into `wire::prepare` -> `tool_wire::project_tool_wire`.
    pub wire_extras: Option<serde_json::Map<String, Value>>,
    /// Optional OAuth token manager enabling singleflight HTTP 401 forced refresh
    /// and 1x seamless retry before any stream delta is emitted.
    pub oauth_manager: Option<Arc<OAuthTokenManager>>,
    /// Owner user ID attributed to circuit-breaker isolation and durable
    /// quota-exhaustion callbacks (`0` when unattributed).
    pub owner_user_id: u64,
    /// Optional on-demand fallback route resolver for catalog fallback models
    /// not materialized eagerly in `self.routes` at Turn startup.
    pub lazy_fallback_routes: Option<Arc<dyn LazyFallbackRouteResolver>>,
}

impl<T> ResilientStreamingProvider<T> {
    /// Returns `true` when `self.routes` (or `self.lazy_fallback_routes`)
    /// contains at least one model other than `current_model` with at least one
    /// currently healthy (non-`Open`) target.
    pub fn has_healthy_alternate_model(&self, current_model: &str) -> bool {
        let eager = self.routes.iter().any(|(model, targets)| {
            if model == current_model || targets.is_empty() {
                return false;
            }
            match &self.circuit_breaker {
                Some(cb) => cb.has_available_target_for_owner(self.owner_user_id, targets),
                None => true,
            }
        });
        if eager {
            return true;
        }
        self.lazy_fallback_routes.as_ref().is_some_and(|lazy| {
            lazy.has_healthy_alternate_model(
                current_model,
                self.circuit_breaker.as_deref(),
                self.owner_user_id,
            )
        })
    }

    /// Ranked unique provider identifiers (falling back to `endpoint_key()` when
    /// `provider_id` is empty) of currently non-`Open` targets for `model`.
    pub fn healthy_providers_for_model(&self, model: &str) -> Vec<String> {
        if let Some(targets) = self.routes.get(model) {
            return collect_healthy_providers(
                targets,
                self.circuit_breaker.as_deref(),
                self.owner_user_id,
            );
        }
        self.lazy_fallback_routes
            .as_ref()
            .and_then(|lazy| {
                lazy.healthy_providers(model, self.circuit_breaker.as_deref(), self.owner_user_id)
            })
            .unwrap_or_default()
    }
}

impl<T: StreamingTransportPort> ResilientStreamingProvider<T> {
    pub(in crate::engine) fn sleep(&self, duration: Duration, cancel: &CancelToken) -> bool {
        match &self.sleep_fn {
            Some(hook) => hook(duration, cancel),
            None => interruptible_sleep(duration, cancel),
        }
    }

    pub(in crate::engine) fn request_may_carry_prompt_cache_key(
        &self,
        target: &WireEndpointTarget,
    ) -> bool {
        self.wire_extras.as_ref().is_some_and(|extras| {
            extras.contains_key("prompt_cache_key") || extras.contains_key("_prompt_cache_key")
        }) || (!self.lineage.is_empty() && supports_openai_prompt_cache_key(target))
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::engine) fn prepare_for_target(
        &self,
        request: &ProviderRequest,
        target: &WireEndpointTarget,
        metered_protocol: Option<Protocol>,
        output_cap: Option<u64>,
        omit_tools: bool,
        fold_system: bool,
        omit_stream_options: bool,
        omit_encrypted_reasoning: bool,
        omit_meta_images: bool,
        omit_prompt_cache_key: bool,
    ) -> Result<PreparedRequest, String> {
        let should_strip_meta_images = omit_meta_images
            || !model_supports_vision(&target.wire_model_id, target.inference_profile.as_ref());
        let base_messages = if should_strip_meta_images
            && request
                .messages
                .iter()
                .any(|m| m.is_meta && !m.images.is_empty())
        {
            strip_meta_tool_images(&request.messages)
        } else {
            request.messages.clone()
        };
        let messages = if fold_system {
            fold_system_messages(&base_messages)
        } else {
            base_messages
        };
        let wire_request = ProviderRequest {
            allow_tools: request.allow_tools && !omit_tools,
            model: target.wire_model_id.clone(),
            messages,
            round: request.round,
        };
        let mut merged_extras = self.wire_extras.clone().unwrap_or_default();
        // Derive extended cache TTL strictly from the route/profile latched at
        // conversation/epoch start (zero per-round ambient env polling).
        let latched_extended_ttl = merged_extras
            .shift_remove("_extended_cache_ttl")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let profile_extended_ttl = target
            .inference_profile
            .as_ref()
            .and_then(|p| p.get("features"))
            .and_then(|f| f.get("extended_cache_ttl"))
            .and_then(Value::as_str)
            == Some("supported");
        let extended_cache_ttl = latched_extended_ttl || profile_extended_ttl;
        let default_profiles =
            default_gateway_profiles(&target.base_url, target.protocol, &target.wire_model_id);
        let route = RouteSpec {
            base_url: &target.base_url,
            api_key: &target.api_key,
            gateway_profiles: &default_profiles,
            inference_profile: target.inference_profile.as_ref(),
            extended_cache_ttl,
            lineage: &self.lineage,
            working_dir: &self.working_dir,
        };
        // Adapt the Turn's reasoning request to this concrete target's declared
        // `inference_profile` and wire protocol so cross-model failover, startup
        // failover, undocumented effort ladders, and unprofiled/non-reasoning
        // destinations degrade cleanly instead of aborting pre-flight with
        // `ReasoningContractError`.
        let persistent_route_supported = target.inference_profile.as_ref().is_some_and(|profile| {
            tofu_model_routing::controls::persistent_route(
                profile,
                target.protocol.name(),
                &target.base_url,
                &target.wire_model_id,
            )
            .is_some()
        });
        let adapted_reasoning = self.reasoning.as_ref().and_then(|r| {
            crate::reasoning::adapt_request_for_profile(
                r,
                target.inference_profile.as_ref(),
                Some(target.protocol.name()),
                persistent_route_supported,
                true,
            )
        });
        let options = RequestOptions {
            protocol: target.protocol,
            route,
            max_tokens: output_cap.map_or(target.max_tokens, |cap| cap.min(target.max_tokens)),
            temperature: self.temperature,
            tools: if omit_tools {
                None
            } else {
                self.tools.as_deref()
            },
            reasoning: adapted_reasoning.as_ref(),
        };
        if omit_prompt_cache_key {
            // 400 self-heal: omit the field on the single retry (including any
            // caller-supplied wire extras).
            merged_extras.shift_remove("_prompt_cache_key");
            merged_extras.shift_remove("prompt_cache_key");
        } else if !self.lineage.is_empty()
            && !merged_extras.contains_key("_prompt_cache_key")
            && !merged_extras.contains_key("prompt_cache_key")
            && supports_openai_prompt_cache_key(target)
        {
            merged_extras.insert(
                "_prompt_cache_key".into(),
                json!(derive_prompt_cache_key(
                    &self.lineage,
                    &target.wire_model_id
                )),
            );
        }
        if metered_protocol.is_some_and(|protocol| protocol != target.protocol) {
            return Err("The metered request protocol does not match the admitted route".into());
        }
        let stream_usage_unsupported = target
            .inference_profile
            .as_ref()
            .and_then(|p| p.get("features"))
            .and_then(Value::as_object)
            .is_some_and(|features| {
                features
                    .get("stream_include_usage")
                    .or_else(|| features.get("stream_options"))
                    .and_then(Value::as_str)
                    == Some("unsupported")
            });
        if (omit_stream_options || stream_usage_unsupported) && metered_protocol.is_none() {
            merged_extras.insert("_tofuOmitStreamOptions".into(), json!(true));
        }
        if let Some(hint) = target.responses_account_hint() {
            merged_extras.insert("_tofuResponsesAccountHint".into(), json!(hint));
        }
        if omit_encrypted_reasoning {
            merged_extras.insert("_tofuOmitEncryptedReasoning".into(), json!(true));
        }
        let is_claude_oauth = target.is_claude_oauth_endpoint();
        if is_claude_oauth {
            merged_extras.insert("_tofuClaudeOAuthCloak".into(), json!(true));
        }
        let extras_ref = (!merged_extras.is_empty()).then_some(&merged_extras);
        let mut prepared = prepare_with_extras(&wire_request, &options, extras_ref)
            .map_err(|err| err.to_string())?;
        let vendor =
            ProviderVendor::detect(&target.provider_id, &target.base_url, &target.wire_model_id);
        apply_vendor_adaptations(
            &mut prepared.sealed,
            target.protocol,
            vendor,
            target.api_key.is_empty(),
            None,
        );
        merge_extra_headers(&mut prepared.sealed, &target.extra_headers);
        if target.is_codex_endpoint() {
            let mut codex_dynamic: Vec<(String, String)> = Vec::new();
            if !self.lineage.is_empty() {
                let stable_session = codex_lineage_uuid(&self.lineage);
                codex_dynamic.push(("session-id".to_owned(), stable_session.clone()));
                codex_dynamic.push(("session_id".to_owned(), stable_session.clone()));
                codex_dynamic.push(("thread-id".to_owned(), stable_session));
            }
            codex_dynamic.push(("x-client-request-id".to_owned(), fresh_request_uuid()));
            if !target.wire_model_id.trim().is_empty() {
                codex_dynamic.push((
                    "x-codex-routing-hint".to_owned(),
                    format!("model={}", target.wire_model_id.trim()),
                ));
            }
            if let Some(ref cb) = self.circuit_breaker {
                if let Some(turn_state) = cb.codex_turn_state_for_owner(
                    self.owner_user_id,
                    &self.lineage,
                    &target.endpoint_key(),
                ) {
                    codex_dynamic.push(("x-codex-turn-state".to_owned(), turn_state));
                }
            }
            merge_extra_headers(&mut prepared.sealed, &codex_dynamic);
        }
        if is_claude_oauth {
            prepared.sealed.url = tofu_oauth::cloaking::claude_oauth_url(&prepared.sealed.url);
        }
        Ok(prepared)
    }

    #[cfg(test)]
    pub(in crate::engine) fn maybe_apply_gemini_explicit_cache(
        &self,
        request: &ProviderRequest,
        target: &WireEndpointTarget,
        prepared: &mut PreparedRequest,
        attempt_trace: &str,
        cancel: &CancelToken,
        registry: &GeminiExplicitCacheRegistry,
    ) -> Option<String> {
        self.maybe_apply_gemini_explicit_cache_partitioned(
            request,
            target,
            prepared,
            attempt_trace,
            cancel,
            registry,
        )
        .map(|k| k.cache_key)
    }

    pub(in crate::engine) fn maybe_apply_gemini_explicit_cache_partitioned(
        &self,
        request: &ProviderRequest,
        target: &WireEndpointTarget,
        prepared: &mut PreparedRequest,
        attempt_trace: &str,
        cancel: &CancelToken,
        registry: &GeminiExplicitCacheRegistry,
    ) -> Option<GeminiCachePartitionKey> {
        if target.protocol != Protocol::Gemini || !registry.allows_host(&target.base_url) {
            return None;
        }
        let min_tokens = gemini_explicit_cache_min_tokens(
            &target.wire_model_id,
            target.inference_profile.as_ref(),
        )?;
        let archived_prefix_contents = count_gemini_archived_prefix_contents(&request.messages);
        let mut prefix = wire::gemini_extract_cacheable_prefix_from_payload(
            &target.wire_model_id,
            &prepared.sealed.payload,
            archived_prefix_contents,
        )?;
        // Conservative UTF-8 byte-to-token lower-bound against Google's documented
        // API floor so sub-minimum prefixes never incur wasted create calls.
        if prefix.prefix_bytes / 4 < min_tokens {
            return None;
        }

        let partition_key = GeminiCachePartitionKey::for_target(
            self.owner_user_id,
            target,
            prefix.cache_key.clone(),
        );
        let now = SystemTime::now();
        let cache_name = match registry.get_live_partitioned(&partition_key, now) {
            Some(existing) => existing,
            None => {
                if registry.is_create_failed_partitioned(&partition_key, now) {
                    return None;
                }
                if !registry.try_begin_create_partitioned(&partition_key) {
                    // Single-flight: another request is already creating this
                    // exact cache prefix; proceed uncached without stampeding.
                    return None;
                }
                let create_body = std::mem::take(&mut prefix.create_body);
                let mut create_status: Option<u16> = None;
                let result = (|| -> Option<String> {
                    let create_url = wire::gemini_cached_contents_url(&target.base_url);
                    let create_req = SealedRequest {
                        url: create_url,
                        headers: prepared.sealed.headers.clone(),
                        payload: create_body,
                        tool_names: Vec::new(),
                    };
                    let create_trace = format!("{attempt_trace}-gcache");
                    let stream = self
                        .transport
                        .open_stream(&create_req, &create_trace, cancel)
                        .ok()?;
                    create_status = Some(stream.status);
                    if stream.status != 200 {
                        return None;
                    }
                    let mut body = Vec::new();
                    if stream
                        .reader
                        .take((MAX_HEADER_BYTES as u64).saturating_add(1))
                        .read_to_end(&mut body)
                        .is_err()
                        || body.len() > MAX_HEADER_BYTES
                    {
                        return None;
                    }
                    let created: Value = serde_json::from_slice(&body).ok()?;
                    let name = created
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())?
                        .to_owned();
                    let expire_time = created
                        .get("expireTime")
                        .and_then(Value::as_str)
                        .and_then(parse_rfc3339_system_time)?;
                    if SystemTime::now() >= expire_time {
                        return None;
                    }
                    registry.insert_partitioned(partition_key.clone(), name.clone(), expire_time);
                    Some(name)
                })();
                registry.finish_create_partitioned(&partition_key);
                match result {
                    Some(name) => name,
                    None => {
                        if !cancel.is_cancelled()
                            && create_status.is_some_and(is_deterministic_gemini_cache_rejection)
                        {
                            registry.record_create_failure_partitioned(
                                partition_key,
                                SystemTime::now(),
                            );
                        }
                        return None;
                    }
                }
            }
        };

        let rewritten = wire::gemini_apply_cached_content_from_prefix(prefix, &cache_name)?;
        prepared.sealed.payload = rewritten;
        Some(partition_key)
    }

    /// Execute one request across ranked endpoints with bounded transient retry,
    /// circuit-breaker health filtering, and failover, returning the final
    /// `ProviderOutcome` and attempt count.
    pub fn stream_with_stats(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> (ProviderOutcome, u32) {
        self.stream_with_policy(
            request,
            on_item,
            cancel,
            None,
            None,
            None,
            None,
            false,
            GeminiExplicitCacheRegistry::global(),
        )
    }

    /// Testable variant injecting an isolated [`GeminiExplicitCacheRegistry`].
    pub fn stream_with_gemini_cache_registry(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
        gemini_cache: &GeminiExplicitCacheRegistry,
    ) -> (ProviderOutcome, u32) {
        self.stream_with_policy(
            request,
            on_item,
            cancel,
            None,
            None,
            None,
            None,
            false,
            gemini_cache,
        )
    }

    pub(in crate::engine) fn stream_resident_reply(
        &self,
        request: &ProviderRequest,
        facts: Option<&mut crate::engine::ports::WorkingFactWireInput<'_>>,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        self.stream_with_policy(
            request,
            on_item,
            cancel,
            None,
            None,
            None,
            facts,
            true,
            GeminiExplicitCacheRegistry::global(),
        )
        .0
    }

    /// A durable physical intent permits exactly one metered chat request.
    pub(in crate::engine) fn stream_metered_chat_once(
        &self,
        request: &ProviderRequest,
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        self.stream_metered_chat_with_stats(request, cancel).0
    }

    /// Execute one metered chat request and report whether transport was entered.
    pub fn stream_metered_chat_with_stats(
        &self,
        request: &ProviderRequest,
        cancel: &CancelToken,
    ) -> (ProviderOutcome, u32) {
        self.stream_with_policy(
            request,
            &mut |_| {},
            cancel,
            Some(Protocol::OpenAi),
            None,
            None,
            None,
            false,
            GeminiExplicitCacheRegistry::global(),
        )
    }

    pub(in crate::engine) fn stream_metered_chat_with_cap(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
        output_cap: u64,
    ) -> (ProviderOutcome, u32) {
        self.stream_with_policy(
            request,
            on_item,
            cancel,
            Some(Protocol::OpenAi),
            Some(output_cap),
            None,
            None,
            false,
            GeminiExplicitCacheRegistry::global(),
        )
    }

    /// Execute exactly one OpenAI Chat exchange and retain its billing evidence.
    /// The caller must commit the physical request's wallet authorization first.
    pub fn stream_metered_chat_with_evidence(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
        output_cap: u64,
    ) -> (ProviderOutcome, MeteredChatEvidence) {
        self.metered_exchange(Protocol::OpenAi, request, on_item, cancel, output_cap, None)
    }

    /// Bind the wallet immediately after the exact exchange has been sealed.
    /// A refused admission stops the physical call before entering transport.
    pub fn stream_authorized_metered_chat(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
        output_cap: u64,
        authorize: &mut dyn FnMut() -> Result<(), String>,
    ) -> (ProviderOutcome, MeteredChatEvidence) {
        self.metered_exchange(
            Protocol::OpenAi,
            request,
            on_item,
            cancel,
            output_cap,
            Some(authorize),
        )
    }

    pub(in crate::engine) fn metered_exchange(
        &self,
        protocol: Protocol,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
        output_cap: u64,
        authorize: Option<&mut dyn FnMut() -> Result<(), String>>,
    ) -> (ProviderOutcome, MeteredChatEvidence) {
        let mut evidence = MeteredChatEvidence::default();
        if output_cap == 0 {
            return (
                ProviderOutcome::Internal {
                    detail: "Metered chat requires a positive output budget".into(),
                },
                evidence,
            );
        }
        let (outcome, _) = self.stream_with_policy(
            request,
            on_item,
            cancel,
            Some(protocol),
            Some(output_cap),
            Some(MeteredChatDispatch {
                evidence: &mut evidence,
                authorize,
            }),
            None,
            false,
            GeminiExplicitCacheRegistry::global(),
        );
        (outcome, evidence)
    }

    pub(in crate::engine) fn build_llm_audit_record(
        &self,
        request: &ProviderRequest,
        target: &WireEndpointTarget,
        attempt_trace: &str,
        attempt: u32,
        outcome: &ProviderOutcome,
        elapsed_ms: Option<u64>,
        first_token_ms: Option<u64>,
    ) -> tofu_core_utils::llm_audit::LlmAuditRecord {
        use tofu_core_utils::llm_audit::{
            classify_http_error_kind, extract_endpoint_host, populate_usage_from_json,
            LlmAuditRecord,
        };
        let mut rec = LlmAuditRecord {
            ts: current_unix_ms() as i64,
            owner_user_id: self.owner_user_id,
            trace_id: attempt_trace.to_owned(),
            lineage: self.lineage.clone(),
            provider_id: target.provider_id.clone(),
            subscription_provider: target.subscription_provider.clone(),
            credential_id: target.credential_id.clone(),
            account_id: target.account_id.clone(),
            logical_model: request.model.clone(),
            wire_model: target.wire_model_id.clone(),
            protocol: target.protocol.name().to_owned(),
            endpoint_host: extract_endpoint_host(&target.base_url),
            round: request.round,
            attempt,
            elapsed_ms,
            first_token_ms,
            ..LlmAuditRecord::default()
        };
        match outcome {
            ProviderOutcome::Completed { usage, .. } => {
                rec.status = "ok".to_owned();
                rec.http_status = Some(200);
                populate_usage_from_json(&mut rec, &request.model, usage);
            }
            ProviderOutcome::HttpError { status, detail, .. } => {
                rec.status = "http_error".to_owned();
                rec.http_status = Some(*status);
                rec.error_kind = classify_http_error_kind(*status, detail).to_owned();
            }
            ProviderOutcome::Dropped { .. } => {
                rec.status = "dropped".to_owned();
                rec.error_kind = "network".to_owned();
            }
            ProviderOutcome::Cancelled { .. } => {
                rec.status = "cancelled".to_owned();
                rec.error_kind = "cancelled".to_owned();
            }
            ProviderOutcome::Internal { .. } => {
                rec.status = "internal_error".to_owned();
                rec.error_kind = "internal".to_owned();
            }
            ProviderOutcome::RouteUnavailable { .. } => {
                rec.status = "route_unavailable".to_owned();
                rec.error_kind = "route_unavailable".to_owned();
            }
            ProviderOutcome::ContentFilter { .. } => {
                rec.status = "content_filter".to_owned();
                rec.error_kind = "content_filter".to_owned();
            }
            ProviderOutcome::ContextOverflow { .. } => {
                rec.status = "context_overflow".to_owned();
                rec.error_kind = "context_overflow".to_owned();
            }
        }
        rec
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::engine) fn emit_llm_audit(
        &self,
        request: &ProviderRequest,
        target: &WireEndpointTarget,
        attempt_trace: &str,
        attempt: u32,
        outcome: &ProviderOutcome,
        elapsed_ms: Option<u64>,
        first_token_ms: Option<u64>,
    ) {
        if tofu_core_utils::llm_audit::configured_logs_dir().is_none() {
            return;
        }
        let rec = self.build_llm_audit_record(
            request,
            target,
            attempt_trace,
            attempt,
            outcome,
            elapsed_ms,
            first_token_ms,
        );
        let _ = tofu_core_utils::llm_audit::record(rec);
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::engine) fn stream_with_policy(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
        metered_protocol: Option<Protocol>,
        output_cap: Option<u64>,
        mut dispatch: Option<MeteredChatDispatch<'_, '_>>,
        mut fact_input: Option<&mut crate::engine::ports::WorkingFactWireInput<'_>>,
        retry_complete_empty_stop: bool,
        gemini_cache: &GeminiExplicitCacheRegistry,
    ) -> (ProviderOutcome, u32) {
        let lazy_targets_owned: Vec<WireEndpointTarget>;
        let targets: &[WireEndpointTarget] =
            match self.routes.get(&request.model).filter(|v| !v.is_empty()) {
                Some(v) => v.as_slice(),
                None => match self
                    .lazy_fallback_routes
                    .as_ref()
                    .and_then(|lazy| lazy.resolve_targets(&request.model))
                    .filter(|v| !v.is_empty())
                {
                    Some(v) => {
                        lazy_targets_owned = v;
                        lazy_targets_owned.as_slice()
                    }
                    None => {
                        return (
                            ProviderOutcome::Internal {
                                detail: format!(
                                    "undeclared model {:?} refused by resident provider route",
                                    request.model
                                ),
                            },
                            0,
                        );
                    }
                },
            };
        let (max_total, max_passes) = if metered_protocol.is_some() {
            (1, 0)
        } else {
            (
                self.retry.max_total_attempts.max(1),
                self.retry.max_retries_per_endpoint,
            )
        };
        let lineage_model_key = if self.lineage.is_empty() {
            String::new()
        } else {
            format!("{}|{}", self.lineage, request.model)
        };
        let mut total_attempts: u32 = 0;
        let mut last_outcome: Option<ProviderOutcome> = None;
        let mut failed_sources: Vec<Value> = Vec::new();
        let mut skipped_endpoint_keys: HashSet<String> = HashSet::new();
        // Set once the ChatGPT-account Codex endpoint rejects this model as not
        // in its accessible catalog: sibling accounts on the same provider
        // share that catalog, so skip them without issuing redundant 400s.
        let mut codex_chatgpt_model_unsupported = false;
        let mut first_failed_provider: Option<(String, &'static str)> = None;
        let max_backoff_secs = self.retry.max_backoff.as_secs();
        let max_backoff_ms = u64::try_from(self.retry.max_backoff.as_millis()).unwrap_or(u64::MAX);

        if let Some(ref cb) = self.circuit_breaker {
            if !cb.has_available_target_for_owner(self.owner_user_id, targets) {
                let now_ms = cb.now_ms();
                let all_exceed_exact_backoff = targets.iter().all(|t| {
                    cb.target_open_until_for_owner(self.owner_user_id, t)
                        .is_some_and(|(reset_ms, is_exact, is_quota, _)| {
                            is_quota
                                || (is_exact && reset_ms.saturating_sub(now_ms) > max_backoff_ms)
                        })
                });
                let all_hard_blocked =
                    cb.all_targets_hard_blocked_for_owner(self.owner_user_id, targets);
                if self.has_healthy_alternate_model(&request.model)
                    || all_exceed_exact_backoff
                    || all_hard_blocked
                {
                    if let Some(outcome) = build_all_unavailable_outcome(
                        &request.model,
                        targets,
                        cb,
                        self.owner_user_id,
                        now_ms,
                    ) {
                        return (outcome, total_attempts);
                    }
                }
            }
        }

        for pass in 0..=max_passes {
            let mut pass_retry_after: Option<u64> = None;
            let mut had_transient = false;
            let mut had_rate_limit_or_overload = false;
            let mut pass_all_have_long_reset = true;
            let mut pass_saw_transient = false;
            let eligible_targets: Vec<WireEndpointTarget> = targets
                .iter()
                .filter(|t| !skipped_endpoint_keys.contains(&t.endpoint_key()))
                .cloned()
                .collect();
            if eligible_targets.is_empty() {
                break;
            }
            let candidate_targets: Vec<&WireEndpointTarget> = match &self.circuit_breaker {
                Some(cb) => cb.select_available_for_lineage_for_owner(
                    self.owner_user_id,
                    &eligible_targets,
                    &lineage_model_key,
                ),
                None => eligible_targets.iter().collect(),
            };
            if candidate_targets.is_empty() {
                if let Some(ref cb) = self.circuit_breaker {
                    let now_ms = cb.now_ms();
                    if let Some(outcome) = build_all_unavailable_outcome(
                        &request.model,
                        &eligible_targets,
                        cb,
                        self.owner_user_id,
                        now_ms,
                    ) {
                        return (outcome, total_attempts);
                    }
                }
                break;
            }
            let total_candidates = candidate_targets.len();

            for (cand_idx, base_target) in candidate_targets.into_iter().enumerate() {
                if cancel.is_cancelled() {
                    return (
                        ProviderOutcome::Cancelled {
                            partial_text: String::new(),
                        },
                        total_attempts,
                    );
                }
                if codex_chatgpt_model_unsupported && is_codex_chatgpt_account_endpoint(base_target)
                {
                    skipped_endpoint_keys.insert(base_target.endpoint_key());
                    continue;
                }
                if total_attempts >= max_total {
                    break;
                }
                total_attempts += 1;

                let mut omit_tools = false;
                let mut fold_system = false;
                let mut omit_stream_options = false;
                let mut omit_prompt_cache_key = false;
                let mut omit_encrypted_reasoning = false;
                let mut omit_meta_images = false;
                let mut geo_healed = false;
                let mut skip_gemini_explicit_cache = false;
                let mut refreshed_401 = false;
                let mut refreshed_target: Option<WireEndpointTarget> = None;
                loop {
                    if cancel.is_cancelled() {
                        return (
                            ProviderOutcome::Cancelled {
                                partial_text: String::new(),
                            },
                            total_attempts,
                        );
                    }
                    let target = refreshed_target.as_ref().unwrap_or(base_target);
                    let mut prepared = match self.prepare_for_target(
                        request,
                        target,
                        metered_protocol,
                        output_cap,
                        omit_tools,
                        fold_system,
                        omit_stream_options,
                        omit_encrypted_reasoning,
                        omit_meta_images,
                        omit_prompt_cache_key,
                    ) {
                        Ok(p) => p,
                        Err(detail) => {
                            last_outcome = Some(ProviderOutcome::Internal { detail });
                            break;
                        }
                    };
                    let mut admitted_facts = false;
                    if let Some(input) = fact_input.as_mut() {
                        admitted_facts =
                            contains_system_section(&prepared.sealed.payload, input.content)
                                && (input.admit)();
                        if !admitted_facts {
                            let base = input.without_section(request);
                            prepared = match self.prepare_for_target(
                                &base,
                                target,
                                metered_protocol,
                                output_cap,
                                omit_tools,
                                fold_system,
                                omit_stream_options,
                                omit_encrypted_reasoning,
                                omit_meta_images,
                                omit_prompt_cache_key,
                            ) {
                                Ok(p) => p,
                                Err(detail) => {
                                    last_outcome = Some(ProviderOutcome::Internal { detail });
                                    break;
                                }
                            };
                        }
                    }

                    let attempt_trace = if total_attempts == 1
                        && !omit_tools
                        && !fold_system
                        && !omit_stream_options
                        && !omit_prompt_cache_key
                        && !omit_encrypted_reasoning
                        && !omit_meta_images
                        && !geo_healed
                        && !skip_gemini_explicit_cache
                        && !refreshed_401
                    {
                        self.trace_id.clone()
                    } else {
                        format!(
                            "{}-a{}{}{}{}{}{}{}{}{}{}",
                            self.trace_id,
                            total_attempts,
                            if omit_tools { "-notools" } else { "" },
                            if fold_system { "-nosys" } else { "" },
                            if omit_stream_options {
                                "-nostreamopts"
                            } else {
                                ""
                            },
                            if omit_prompt_cache_key {
                                "-nopcache"
                            } else {
                                ""
                            },
                            if omit_encrypted_reasoning {
                                "-noenc"
                            } else {
                                ""
                            },
                            if omit_meta_images { "-noimg" } else { "" },
                            if geo_healed { "-geo" } else { "" },
                            if skip_gemini_explicit_cache {
                                "-nogcache"
                            } else {
                                ""
                            },
                            if refreshed_401 { "-reauth" } else { "" }
                        )
                    };
                    let active_gemini_cache_key =
                        if metered_protocol.is_none() && !skip_gemini_explicit_cache {
                            self.maybe_apply_gemini_explicit_cache_partitioned(
                                request,
                                target,
                                &mut prepared,
                                &attempt_trace,
                                cancel,
                                gemini_cache,
                            )
                        } else {
                            None
                        };
                    if cancel.is_cancelled() {
                        return (
                            ProviderOutcome::Cancelled {
                                partial_text: String::new(),
                            },
                            total_attempts,
                        );
                    }
                    let ep_key = target.endpoint_key();
                    if let Some(dispatch) = dispatch.as_mut() {
                        if let Some(authorize) = dispatch.authorize.as_mut() {
                            if let Err(detail) = authorize() {
                                return (ProviderOutcome::Internal { detail }, total_attempts);
                            }
                        }
                        dispatch.evidence.entered_transport = true;
                    }

                    let stream_started = Instant::now();
                    match self
                        .transport
                        .open_stream(&prepared.sealed, &attempt_trace, cancel)
                    {
                        Err(TransportFailure::Cancelled) => {
                            let outcome = ProviderOutcome::Cancelled {
                                partial_text: String::new(),
                            };
                            self.emit_llm_audit(
                                request,
                                target,
                                &attempt_trace,
                                total_attempts,
                                &outcome,
                                Some(stream_started.elapsed().as_millis() as u64),
                                None,
                            );
                            return (outcome, total_attempts);
                        }
                        Err(TransportFailure::Internal(detail)) => {
                            let outcome = ProviderOutcome::Internal { detail };
                            self.emit_llm_audit(
                                request,
                                target,
                                &attempt_trace,
                                total_attempts,
                                &outcome,
                                Some(stream_started.elapsed().as_millis() as u64),
                                None,
                            );
                            return (outcome, total_attempts);
                        }
                        Err(TransportFailure::NotDelivered(detail)) => {
                            // Provably not delivered: no request bytes were sent,
                            // or the body/END_STREAM was not completed. Safe to
                            // replay on a fresh connection/route within the
                            // bounded budget.
                            if let Some(ref cb) = self.circuit_breaker {
                                cb.record_target_transient_failure_for_owner(
                                    self.owner_user_id,
                                    target,
                                    &request.model,
                                    None,
                                    Some("endpoint_unreachable"),
                                    &detail,
                                );
                            }
                            had_transient = true;
                            pass_saw_transient = true;
                            pass_all_have_long_reset = false;
                            let outcome = ProviderOutcome::Dropped {
                                partial_text: String::new(),
                                detail,
                            };
                            self.emit_llm_audit(
                                request,
                                target,
                                &attempt_trace,
                                total_attempts,
                                &outcome,
                                Some(stream_started.elapsed().as_millis() as u64),
                                None,
                            );
                            last_outcome = Some(outcome);
                            break;
                        }
                        Err(TransportFailure::DeliveryUnknown(detail)) => {
                            // Request body was fully sent but no response head
                            // arrived. The upstream may have processed/billed it;
                            // automatic replay risks double-charge. Surface the
                            // ambiguity to the caller (no blind replay).
                            let outcome = ProviderOutcome::Dropped {
                                partial_text: String::new(),
                                detail: delivery_unknown_outcome_detail(detail),
                            };
                            self.emit_llm_audit(
                                request,
                                target,
                                &attempt_trace,
                                total_attempts,
                                &outcome,
                                Some(stream_started.elapsed().as_millis() as u64),
                                None,
                            );
                            return (outcome, total_attempts);
                        }
                        Err(TransportFailure::StreamAborted(detail)) => {
                            let outcome = ProviderOutcome::Dropped {
                                partial_text: String::new(),
                                detail,
                            };
                            self.emit_llm_audit(
                                request,
                                target,
                                &attempt_trace,
                                total_attempts,
                                &outcome,
                                Some(stream_started.elapsed().as_millis() as u64),
                                None,
                            );
                            return (outcome, total_attempts);
                        }
                        Err(TransportFailure::RouteUnavailable(reason)) => {
                            // Pre-dispatch availability failure: retryable without
                            // treating the request as delivered or marking the
                            // provider endpoint itself unhealthy.
                            had_transient = true;
                            pass_saw_transient = true;
                            pass_all_have_long_reset = false;
                            let outcome = ProviderOutcome::RouteUnavailable { reason };
                            self.emit_llm_audit(
                                request,
                                target,
                                &attempt_trace,
                                total_attempts,
                                &outcome,
                                Some(stream_started.elapsed().as_millis() as u64),
                                None,
                            );
                            last_outcome = Some(outcome);
                            break;
                        }
                        Ok(stream) => {
                            let header_retry_after = stream.retry_after_secs;
                            let response_meta = stream.response_meta.clone();
                            let mut emitted_any = false;
                            let mut first_token_ms: Option<u64> = None;
                            let mut report = stream_decode(
                                &prepared,
                                stream,
                                &attempt_trace,
                                &mut |item| {
                                    if first_token_ms.is_none()
                                        && matches!(
                                            item,
                                            StreamItem::Text(_)
                                                | StreamItem::Thinking(_)
                                                | StreamItem::ToolCall(_)
                                        )
                                    {
                                        first_token_ms =
                                            Some(stream_started.elapsed().as_millis() as u64);
                                    }
                                    emitted_any = true;
                                    on_item(item);
                                },
                                cancel,
                            );
                            let stream_elapsed_ms = stream_started.elapsed().as_millis() as u64;
                            self.emit_llm_audit(
                                request,
                                target,
                                &attempt_trace,
                                total_attempts,
                                &report.outcome,
                                Some(stream_elapsed_ms),
                                first_token_ms,
                            );
                            if let Some(dispatch) = dispatch.as_mut() {
                                dispatch.evidence.usage = match metered_protocol {
                                    Some(Protocol::OpenAi) => {
                                        report.verified_openai_chat_usage(prepared.protocol)
                                    }
                                    Some(Protocol::Anthropic) => {
                                        report.verified_anthropic_messages_usage(&prepared.model)
                                    }
                                    _ => None,
                                };
                            }
                            if retry_complete_empty_stop
                                && prepared.protocol == Protocol::OpenAi
                                && matches!(report.outcome, ProviderOutcome::Dropped { .. })
                                && report.response.failure.is_none()
                            {
                                if let Some(Ok(StreamOutcome::Finished(done))) = &report.parsed {
                                    // Only a clean Chat stream with an explicit END and no
                                    // authoring content enters the Session's empty-stop counter.
                                    if done.state == "empty_response"
                                        && done.saw_done
                                        && done.saw_finish_reason
                                        && done
                                            .message
                                            .keys()
                                            .all(|key| matches!(key.as_str(), "role" | "content"))
                                    {
                                        let mut usage_val = Value::Object(done.usage.clone());
                                        stamp_dispatch_usage_metadata(
                                            &mut usage_val,
                                            target,
                                            &attempt_trace,
                                            stream_elapsed_ms,
                                            first_token_ms,
                                        );
                                        return (
                                            ProviderOutcome::Completed {
                                                text: String::new(),
                                                tool_calls: Vec::new(),
                                                finish_reason: "stop".to_owned(),
                                                reasoning_blocks: Vec::new(),
                                                usage: usage_val,
                                            },
                                            total_attempts,
                                        );
                                    }
                                }
                            }
                            match &report.outcome {
                                // Do not replay a provider's explicit geographic restriction
                                // on a sibling credential or hand it to connection recovery.
                                ProviderOutcome::HttpError { status, detail, .. }
                                    if is_region_restriction(*status, detail) =>
                                {
                                    return (report.outcome, total_attempts);
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    ..
                                } if metered_protocol.is_none()
                                    && self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && *status == 401
                                    && !refreshed_401
                                    && self.oauth_manager.is_some()
                                    && target.oauth_context.is_some() =>
                                {
                                    refreshed_401 = true;
                                    let (Some(mgr), Some(oauth_ctx)) = (
                                        self.oauth_manager.as_ref(),
                                        target.oauth_context.as_ref(),
                                    ) else {
                                        return (report.outcome, total_attempts);
                                    };
                                    let failed_token = target.bearer_token();
                                    match mgr.force_refresh_access_token_with_cancel(
                                        oauth_ctx.owner_user_id,
                                        &oauth_ctx.tenant_id,
                                        &oauth_ctx.secret_reference,
                                        oauth_ctx.provider_kind,
                                        &failed_token,
                                        cancel,
                                    ) {
                                        Ok(fresh) => {
                                            refreshed_target =
                                                Some(target.with_refreshed_oauth_token(&fresh));
                                            continue;
                                        }
                                        Err(err) => {
                                            if cancel.is_cancelled() {
                                                return (
                                                    ProviderOutcome::Cancelled {
                                                        partial_text: String::new(),
                                                    },
                                                    total_attempts,
                                                );
                                            }
                                            let has_sibling = cand_idx + 1 < total_candidates;
                                            let now_ms = self
                                                .circuit_breaker
                                                .as_ref()
                                                .map(|cb| cb.now_ms())
                                                .unwrap_or_else(current_unix_ms);
                                            if err.kind == RouteResolveErrorKind::CredentialRevoked
                                            {
                                                if let Some(ref cb) = self.circuit_breaker {
                                                    cb.record_supply_failure_for_owner(
                                                        self.owner_user_id,
                                                        target,
                                                        &request.model,
                                                        Some(401),
                                                        Some("credential_revoked"),
                                                        &err.detail,
                                                        true,
                                                    );
                                                }
                                                skipped_endpoint_keys.insert(ep_key);
                                                failed_sources.push(build_failed_source_entry(
                                                    target,
                                                    401,
                                                    "credential_revoked",
                                                    now_ms,
                                                    None,
                                                ));
                                                if first_failed_provider.is_none() {
                                                    first_failed_provider = Some((
                                                        target_source_label(target),
                                                        "credential_revoked",
                                                    ));
                                                }
                                                let revoked_outcome = ProviderOutcome::HttpError {
                                                    status: 401,
                                                    partial_text: String::new(),
                                                    detail: err.detail,
                                                };
                                                if has_sibling {
                                                    last_outcome = Some(revoked_outcome);
                                                    break;
                                                }
                                                return (revoked_outcome, total_attempts);
                                            }
                                            if let Some(ref cb) = self.circuit_breaker {
                                                cb.record_target_transient_failure_for_owner(
                                                    self.owner_user_id,
                                                    target,
                                                    &request.model,
                                                    Some(401),
                                                    Some("oauth_refresh_failed"),
                                                    &err.detail,
                                                );
                                            }
                                            let refresh_outcome = ProviderOutcome::HttpError {
                                                status: 401,
                                                partial_text: String::new(),
                                                detail: err.detail,
                                            };
                                            if has_sibling {
                                                failed_sources.push(build_failed_source_entry(
                                                    target,
                                                    401,
                                                    "oauth_refresh_failed",
                                                    now_ms,
                                                    None,
                                                ));
                                                if first_failed_provider.is_none() {
                                                    first_failed_provider = Some((
                                                        target_source_label(target),
                                                        "oauth_refresh_failed",
                                                    ));
                                                }
                                                had_transient = true;
                                                pass_saw_transient = true;
                                                pass_all_have_long_reset = false;
                                                last_outcome = Some(refresh_outcome);
                                                break;
                                            }
                                            return (refresh_outcome, total_attempts);
                                        }
                                    }
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    detail,
                                } if metered_protocol.is_none()
                                    && self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && *status == 400
                                    && !omit_encrypted_reasoning
                                    && target.protocol == Protocol::Responses
                                    && is_invalid_encrypted_content_error(detail) =>
                                {
                                    omit_encrypted_reasoning = true;
                                    continue;
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    ..
                                } if metered_protocol.is_none()
                                    && self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && matches!(*status, 400 | 403 | 404)
                                    && active_gemini_cache_key.is_some() =>
                                {
                                    if let Some(cache_key) = active_gemini_cache_key.as_ref() {
                                        gemini_cache.evict_partitioned(cache_key);
                                    }
                                    skip_gemini_explicit_cache = true;
                                    continue;
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    detail,
                                } if metered_protocol.is_none()
                                    && self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && *status == 400
                                    && !omit_stream_options
                                    && target.protocol == Protocol::OpenAi
                                    && is_stream_options_unsupported_error(detail) =>
                                {
                                    omit_stream_options = true;
                                    continue;
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    detail,
                                } if metered_protocol.is_none()
                                    && self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && *status == 400
                                    && !omit_prompt_cache_key
                                    && matches!(
                                        target.protocol,
                                        Protocol::OpenAi | Protocol::Responses
                                    )
                                    && self.request_may_carry_prompt_cache_key(target)
                                    && is_prompt_cache_key_unsupported_error(detail) =>
                                {
                                    omit_prompt_cache_key = true;
                                    continue;
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    detail,
                                } if metered_protocol.is_none()
                                    && self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && *status == 400
                                    && !omit_tools
                                    && request.allow_tools
                                    && self.tools.as_ref().is_some_and(|t| !t.is_empty())
                                    && is_function_calling_unsupported_error(detail) =>
                                {
                                    omit_tools = true;
                                    continue;
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    detail,
                                } if metered_protocol.is_none()
                                    && self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && *status == 400
                                    && !fold_system
                                    && request
                                        .messages
                                        .iter()
                                        .any(|m| m.role == crate::engine::types::Role::System)
                                    && is_developer_instruction_unsupported_error(detail) =>
                                {
                                    fold_system = true;
                                    continue;
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    detail,
                                } if metered_protocol.is_none()
                                    && self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && *status == 400
                                    && !omit_meta_images
                                    && request
                                        .messages
                                        .iter()
                                        .any(|m| m.is_meta && !m.images.is_empty())
                                    && is_vision_unsupported_error(detail) =>
                                {
                                    omit_meta_images = true;
                                    continue;
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    detail,
                                } if metered_protocol.is_none()
                                    && self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && !geo_healed
                                    && is_geo_blocked_http_error(*status, detail) =>
                                {
                                    geo_healed = true;
                                    if self.transport.heal_geo_blocked(&prepared.sealed.url) {
                                        continue;
                                    }
                                    if let Some(ref cb) = self.circuit_breaker {
                                        cb.record_supply_failure_for_owner(
                                            self.owner_user_id,
                                            target,
                                            &request.model,
                                            Some(*status),
                                            Some("geo_blocked"),
                                            detail,
                                            false,
                                        );
                                    }
                                    if cand_idx + 1 < total_candidates || !failed_sources.is_empty()
                                    {
                                        let now_ms = self
                                            .circuit_breaker
                                            .as_ref()
                                            .map(|cb| cb.now_ms())
                                            .unwrap_or_else(current_unix_ms);
                                        failed_sources.push(build_failed_source_entry(
                                            target,
                                            *status,
                                            "geo_blocked",
                                            now_ms,
                                            None,
                                        ));
                                        if first_failed_provider.is_none() {
                                            first_failed_provider =
                                                Some((target_source_label(target), "geo_blocked"));
                                        }
                                        skipped_endpoint_keys.insert(ep_key);
                                        last_outcome = Some(report.outcome);
                                        break;
                                    }
                                    return (report.outcome, total_attempts);
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    detail,
                                } if self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && (is_quota_exhausted_http_error(*status, detail)
                                        || (*status == 429
                                            && response_meta.quota.as_ref().is_some_and(
                                                |q| {
                                                    !q.has_credits_override
                                                        && q.exhausted_reset_at_ms.is_some()
                                                },
                                            ))) =>
                                {
                                    let now_ms = self
                                        .circuit_breaker
                                        .as_ref()
                                        .map(|cb| cb.now_ms())
                                        .unwrap_or_else(current_unix_ms);
                                    let exact_reset_ms = resolve_exact_reset_at_ms(
                                        header_retry_after,
                                        &response_meta,
                                        detail,
                                        now_ms,
                                    );
                                    let recorded_reset_ms =
                                        if let Some(ref cb) = self.circuit_breaker {
                                            Some(cb.record_quota_exhausted(
                                                self.owner_user_id,
                                                target,
                                                exact_reset_ms,
                                                detail,
                                                response_meta.quota.clone(),
                                            ))
                                        } else {
                                            exact_reset_ms
                                        };
                                    failed_sources.push(build_failed_source_entry(
                                        target,
                                        *status,
                                        "quota",
                                        now_ms,
                                        recorded_reset_ms,
                                    ));
                                    if first_failed_provider.is_none() {
                                        first_failed_provider =
                                            Some((target_source_label(target), "quota"));
                                    }
                                    // Do NOT set `had_transient = true`: never retry a
                                    // quota-exhausted endpoint on pass 1..N; immediately
                                    // advance to the next healthy sibling credential/provider
                                    // in the same pass, or fail fast to cross-model failover.
                                    last_outcome = Some(report.outcome);
                                    break;
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    detail,
                                } if self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && is_transient_http_status(*status) =>
                                {
                                    let now_ms = self
                                        .circuit_breaker
                                        .as_ref()
                                        .map(|cb| cb.now_ms())
                                        .unwrap_or_else(current_unix_ms);
                                    if matches!(*status, 429 | 529) {
                                        had_rate_limit_or_overload = true;
                                        let exact_reset_ms = resolve_exact_reset_at_ms(
                                            header_retry_after,
                                            &response_meta,
                                            detail,
                                            now_ms,
                                        );
                                        if let Some(ref cb) = self.circuit_breaker {
                                            cb.record_target_rate_limit_for_owner(
                                                self.owner_user_id,
                                                target,
                                                &request.model,
                                                exact_reset_ms,
                                                response_meta.quota.clone(),
                                                detail,
                                            );
                                        }
                                        let delta_secs = exact_reset_ms
                                            .map(|reset_ms| {
                                                reset_ms.saturating_sub(now_ms).div_ceil(1000)
                                            })
                                            .or(header_retry_after);
                                        if let Some(secs) = delta_secs {
                                            pass_retry_after = Some(
                                                pass_retry_after.map_or(secs, |p| p.min(secs)),
                                            );
                                        }
                                        if !delta_secs.is_some_and(|s| s > max_backoff_secs) {
                                            pass_all_have_long_reset = false;
                                        }
                                        let kind = if *status == 429 {
                                            "ratelimit"
                                        } else {
                                            "overloaded"
                                        };
                                        failed_sources.push(build_failed_source_entry(
                                            target,
                                            *status,
                                            kind,
                                            now_ms,
                                            exact_reset_ms,
                                        ));
                                        if first_failed_provider.is_none() {
                                            first_failed_provider =
                                                Some((target_source_label(target), kind));
                                        }
                                    } else {
                                        pass_all_have_long_reset = false;
                                        if let Some(ref cb) = self.circuit_breaker {
                                            cb.record_target_transient_failure_for_owner(
                                                self.owner_user_id,
                                                target,
                                                &request.model,
                                                Some(*status),
                                                Some("upstream_transient"),
                                                detail,
                                            );
                                        }
                                        if let Some(secs) = header_retry_after {
                                            pass_retry_after = Some(
                                                pass_retry_after
                                                    .map_or(secs, |prev| prev.min(secs)),
                                            );
                                        }
                                    }
                                    had_transient = true;
                                    pass_saw_transient = true;
                                    last_outcome = Some(report.outcome);
                                    break;
                                }
                                ProviderOutcome::Completed { .. } => {
                                    if let Some(input) = fact_input.as_mut() {
                                        input.returned = admitted_facts;
                                    }
                                    let bind_sticky = !target.account_id.is_empty()
                                        || !target.subscription_provider.is_empty();
                                    let projected_quota =
                                        if let Some(ref cb) = self.circuit_breaker {
                                            cb.record_target_success_with_telemetry_for_owner(
                                                self.owner_user_id,
                                                target,
                                                &self.lineage,
                                                &lineage_model_key,
                                                bind_sticky,
                                                &response_meta,
                                            )
                                        } else {
                                            response_meta.quota.as_ref().and_then(|q| {
                                                project_subscription_quota_json(q, None)
                                            })
                                        };
                                    if let ProviderOutcome::Completed { ref mut usage, .. } =
                                        report.outcome
                                    {
                                        stamp_dispatch_usage_metadata(
                                            usage,
                                            target,
                                            &attempt_trace,
                                            stream_elapsed_ms,
                                            first_token_ms,
                                        );
                                        if let Some(quota_val) = projected_quota {
                                            if let Some(map) = usage.as_object_mut() {
                                                map.insert(
                                                    "_subscription_quota".to_owned(),
                                                    quota_val,
                                                );
                                            }
                                        }
                                        if let Some((ref from_provider, reason)) =
                                            first_failed_provider
                                        {
                                            let to_provider = target_source_label(target);
                                            if !from_provider.is_empty() || !to_provider.is_empty()
                                            {
                                                if let Some(dispatch) = usage
                                                    .get_mut("_dispatch")
                                                    .and_then(Value::as_object_mut)
                                                {
                                                    dispatch.insert(
                                                        "provider_failover".to_owned(),
                                                        json!({
                                                            "from_provider": from_provider,
                                                            "to_provider": to_provider,
                                                            "reason": reason,
                                                        }),
                                                    );
                                                }
                                            }
                                        }
                                    }
                                    return (report.outcome, total_attempts);
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    detail,
                                } if metered_protocol.is_none()
                                    && self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && (matches!(*status, 401 | 403 | 404 | 410)
                                        || (matches!(*status, 400 | 422)
                                            && is_model_not_found_detail(detail))
                                        || is_geo_blocked_http_error(*status, detail)) =>
                                {
                                    let skip_kind = if is_geo_blocked_http_error(*status, detail) {
                                        "geo_blocked"
                                    } else if matches!(*status, 404 | 410)
                                        || is_model_not_found_detail(detail)
                                    {
                                        "not_found"
                                    } else if *status == 401 {
                                        "unauthorized"
                                    } else {
                                        "permission"
                                    };
                                    if let Some(ref cb) = self.circuit_breaker {
                                        cb.record_supply_failure_for_owner(
                                            self.owner_user_id,
                                            target,
                                            &request.model,
                                            Some(*status),
                                            Some(skip_kind),
                                            detail,
                                            *status == 401 && refreshed_401,
                                        );
                                    }
                                    if cand_idx + 1 < total_candidates || !failed_sources.is_empty()
                                    {
                                        let now_ms = self
                                            .circuit_breaker
                                            .as_ref()
                                            .map(|cb| cb.now_ms())
                                            .unwrap_or_else(current_unix_ms);
                                        if is_codex_chatgpt_account_unsupported_detail(detail)
                                            && is_codex_chatgpt_account_endpoint(target)
                                        {
                                            codex_chatgpt_model_unsupported = true;
                                        }
                                        failed_sources.push(build_failed_source_entry(
                                            target, *status, skip_kind, now_ms, None,
                                        ));
                                        if first_failed_provider.is_none() {
                                            first_failed_provider =
                                                Some((target_source_label(target), skip_kind));
                                        }
                                        skipped_endpoint_keys.insert(ep_key);
                                        last_outcome = Some(report.outcome);
                                        break;
                                    }
                                    return (report.outcome, total_attempts);
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    detail,
                                } if !emitted_any
                                    && partial_text.is_empty()
                                    && !failed_sources.is_empty() =>
                                {
                                    let now_ms = self
                                        .circuit_breaker
                                        .as_ref()
                                        .map(|cb| cb.now_ms())
                                        .unwrap_or_else(current_unix_ms);
                                    let skip_kind = if matches!(*status, 400 | 422) {
                                        "bad_request"
                                    } else {
                                        "http_error"
                                    };
                                    failed_sources.push(build_failed_source_entry(
                                        target, *status, skip_kind, now_ms, None,
                                    ));
                                    return (
                                        ProviderOutcome::HttpError {
                                            status: *status,
                                            partial_text: String::new(),
                                            detail: enrich_multi_source_error_detail(
                                                *status,
                                                &request.model,
                                                detail,
                                                &failed_sources,
                                            ),
                                        },
                                        total_attempts,
                                    );
                                }
                                ProviderOutcome::Dropped {
                                    partial_text,
                                    detail,
                                } if metered_protocol.is_none()
                                    && self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && !detail.starts_with(DEGENERATE_REPETITION_PREFIX)
                                    && !is_delivery_unknown_detail(detail)
                                    && matches!(
                                        report.response.failure,
                                        Some(TransportFailure::StreamAborted(_))
                                    ) =>
                                {
                                    // Upstream sent HTTP 200 response headers
                                    // and then aborted the stream (e.g., H2
                                    // `RST_STREAM(INTERNAL_ERROR)` or TLS/TCP
                                    // drop) before emitting any text, thinking,
                                    // or tool-call delta. Because zero output
                                    // was emitted and this call is non-metered,
                                    // fail over to sibling endpoints or retry
                                    // within the bounded budget.
                                    pass_all_have_long_reset = false;
                                    if let Some(ref cb) = self.circuit_breaker {
                                        cb.record_target_transient_failure_for_owner(
                                            self.owner_user_id,
                                            target,
                                            &request.model,
                                            None,
                                            Some("stream_aborted"),
                                            detail,
                                        );
                                    }
                                    had_transient = true;
                                    pass_saw_transient = true;
                                    last_outcome = Some(report.outcome);
                                    break;
                                }
                                _ => return (report.outcome, total_attempts),
                            }
                        }
                    }
                }
            }

            if !had_transient || pass >= max_passes || total_attempts >= max_total {
                break;
            }
            // Never sleep/backoff on a rate-limited/overloaded model when
            // another healthy fallback model is ready in `self.routes` — return
            // immediately (0 ms) so `session.rs` switches sources at once.
            if had_rate_limit_or_overload && self.has_healthy_alternate_model(&request.model) {
                break;
            }
            // Also fail fast in 0 ms when every tried target explicitly
            // declared an upstream reset strictly beyond `retry.max_backoff`
            // (sleeping `max_backoff` would only poke a still-locked endpoint).
            if pass_saw_transient && pass_all_have_long_reset {
                break;
            }
            let backoff = self.retry.backoff_for_retry(pass, pass_retry_after);
            if !self.sleep(backoff, cancel) {
                return (
                    ProviderOutcome::Cancelled {
                        partial_text: String::new(),
                    },
                    total_attempts,
                );
            }
        }

        let final_outcome = match last_outcome {
            Some(ProviderOutcome::HttpError {
                status,
                partial_text,
                detail,
            }) if !failed_sources.is_empty()
                && (matches!(status, 402 | 429 | 529)
                    || is_quota_exhausted_http_error(status, &detail)) =>
            {
                ProviderOutcome::HttpError {
                    status,
                    partial_text,
                    detail: enrich_rate_limit_error_detail(
                        status,
                        &request.model,
                        &detail,
                        &failed_sources,
                    ),
                }
            }
            Some(ProviderOutcome::HttpError {
                status,
                partial_text,
                detail,
            }) if !failed_sources.is_empty() => ProviderOutcome::HttpError {
                status,
                partial_text,
                detail: enrich_multi_source_error_detail(
                    status,
                    &request.model,
                    &detail,
                    &failed_sources,
                ),
            },
            Some(other) => other,
            None => ProviderOutcome::Internal {
                detail: "provider retry budget exhausted without outcome".into(),
            },
        };
        (final_outcome, total_attempts)
    }
}

impl<T: StreamingTransportPort> ProviderPort for ResilientStreamingProvider<T> {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        self.stream_with_stats(request, on_item, cancel).0
    }

    fn stream_with_working_fact_input(
        &self,
        request: &ProviderRequest,
        input: &mut crate::engine::ports::WorkingFactWireInput<'_>,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        self.stream_with_policy(
            request,
            on_item,
            cancel,
            None,
            None,
            None,
            Some(input),
            false,
            GeminiExplicitCacheRegistry::global(),
        )
        .0
    }

    fn stream_authorized_metered_chat(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
        output_cap: u64,
        authorize: &mut dyn FnMut() -> Result<(), String>,
    ) -> (ProviderOutcome, MeteredChatEvidence) {
        Self::stream_authorized_metered_chat(self, request, on_item, cancel, output_cap, authorize)
    }

    fn stream_authorized_metered_messages(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
        output_cap: u64,
        authorize: &mut dyn FnMut() -> Result<(), String>,
    ) -> (ProviderOutcome, MeteredChatEvidence) {
        self.metered_exchange(
            Protocol::Anthropic,
            request,
            on_item,
            cancel,
            output_cap,
            Some(authorize),
        )
    }
}
