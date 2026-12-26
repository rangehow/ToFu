//! ServeContext and Turn bootstrap: checkpoint adoption, initial messages, provider construction, and crash recovery.

use super::*;

pub(super) struct ServeContext {
    pub(super) client: Arc<StorageV2Client>,
    pub(super) owner_user_id: u64,
    pub(super) data_root: PathBuf,
    pub(super) provider_base_url: Option<String>,
    pub(super) storage_capabilities: Arc<StorageCapabilityAuthority>,
    pub(super) trading_replay: Option<trading_replay::Runner>,
    pub(super) worker_id: String,
    pub(super) registry: Arc<ActiveTurnRegistry>,
    pub(super) swarms: Arc<super::super::resident::SwarmSessionRegistry>,
    pub(super) human_gates: Arc<PendingHumanGateRegistry>,
    pub(super) transport: Arc<HttpStreamingTransport>,
    pub(super) circuit_breaker: Arc<ProviderCircuitBreaker>,
    pub(super) oauth_manager: Arc<OAuthTokenManager>,
    pub(super) redactor: Arc<dyn SettlementRedactor>,
    pub(super) mcp_client: Option<Arc<McpHostClient>>,
    pub(super) web_config: WebToolConfig,
    pub(super) domain_cli: Arc<DomainCliPool>,
    pub(super) browser: Arc<tofu_browser::bridge::BrowserBridge>,
    pub(super) scratch: Option<ScratchBinding>,
    #[cfg(target_os = "linux")]
    pub(super) skill_transfer_scratch: std::sync::OnceLock<Result<ScratchRoot, String>>,
    pub(super) compaction_pool: std::sync::OnceLock<Arc<ResidentCompactionWorker>>,
    pub(super) auto_resume_pause_guard: Option<Value>,
    pub(super) wake_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    pub(super) channel_outbox_wake: Option<Arc<dyn Fn(u64) + Send + Sync>>,
    pub(super) shutdown: Arc<AtomicBool>,
    pub(super) shutdown_cancel: CancelToken,
}

impl ServeContext {
    /// Create a job-scoped [`CancelToken`] linked to `self.shutdown_cancel` via
    /// a [`super::super::cancel::CancelGuard`] so shutdown immediately cancels
    /// unregistered specialized jobs without retaining hooks after exit.
    pub(super) fn linked_shutdown_cancel(
        &self,
    ) -> (CancelToken, super::super::cancel::CancelGuard) {
        let cancel = CancelToken::new();
        let child = cancel.clone();
        let parent = self.shutdown_cancel.clone();
        let guard = self.shutdown_cancel.on_cancel(move || {
            let reason = parent
                .reason()
                .unwrap_or_else(|| "server_shutdown".to_owned());
            child.cancel(&reason);
        });
        (cancel, guard)
    }

    pub(super) fn storage_capabilities(&self) -> StorageCapabilitySnapshot {
        self.storage_capabilities.snapshot()
    }

    pub(super) fn shared_compaction_pool(&self) -> &Arc<ResidentCompactionWorker> {
        self.compaction_pool.get_or_init(|| {
            ResidentCompactionWorker::new_shared_with_cancel(
                Arc::new(ClientCompactionStorage::new(Arc::clone(&self.client))),
                self.shutdown_cancel.clone(),
            )
        })
    }

    pub(super) fn build_compaction_summarizer(
        &self,
        attempt_config: &Map<String, Value>,
        provider: &ResidentStreamingProvider,
        model: &str,
        trace_id: &str,
    ) -> Option<Arc<dyn CompactionSummarizer>> {
        let explicit_model = attempt_config
            .get("compactionModel")
            .or_else(|| attempt_config.get("compaction_model"))
            .or_else(|| attempt_config.get("summaryModel"))
            .or_else(|| attempt_config.get("summary_model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let fallback_targets: Vec<WireEndpointTarget> = provider
            .routes
            .get(model)
            .map(|targets| {
                targets
                    .iter()
                    .map(|target| {
                        let mut cloned = target.clone();
                        cloned.max_tokens =
                            super::super::ledger_runtime::compaction_target_max_tokens(
                                Some(cloned.max_tokens),
                                cloned.inference_profile.as_ref(),
                            );
                        cloned
                    })
                    .collect()
            })
            .unwrap_or_default();
        if explicit_model.is_none() && fallback_targets.is_empty() {
            return None;
        }
        // Defer cheap-model route resolution and credential decryption until a
        // background compaction ticket actually executes: short turns never
        // compact and should not pay a `model_routing.get` + secret-open roundtrip
        // on the Turn startup critical path.
        Some(Arc::new(LazyCompactionSummarizer::new(
            Arc::clone(&self.client),
            self.owner_user_id,
            self.data_root.clone(),
            Arc::clone(&self.oauth_manager),
            Arc::clone(&self.transport),
            Arc::clone(&self.circuit_breaker),
            explicit_model,
            model.to_owned(),
            fallback_targets,
            provider.lineage.clone(),
            provider.working_dir.clone(),
            trace_id.to_owned(),
            self.shutdown_cancel.clone(),
        )))
    }
}

struct LazyCompactionSummarizer {
    client: Arc<StorageV2Client>,
    owner_user_id: u64,
    data_root: PathBuf,
    oauth_manager: Arc<OAuthTokenManager>,
    transport: Arc<HttpStreamingTransport>,
    circuit_breaker: Arc<ProviderCircuitBreaker>,
    explicit_model: Option<String>,
    model: String,
    fallback_targets: Vec<WireEndpointTarget>,
    lineage: String,
    working_dir: String,
    trace_id: String,
    cancel: CancelToken,
    inner: std::sync::OnceLock<Option<Arc<dyn CompactionSummarizer>>>,
}

impl LazyCompactionSummarizer {
    #[allow(clippy::too_many_arguments)]
    fn new(
        client: Arc<StorageV2Client>,
        owner_user_id: u64,
        data_root: PathBuf,
        oauth_manager: Arc<OAuthTokenManager>,
        transport: Arc<HttpStreamingTransport>,
        circuit_breaker: Arc<ProviderCircuitBreaker>,
        explicit_model: Option<String>,
        model: String,
        fallback_targets: Vec<WireEndpointTarget>,
        lineage: String,
        working_dir: String,
        trace_id: String,
        cancel: CancelToken,
    ) -> Self {
        Self {
            client,
            owner_user_id,
            data_root,
            oauth_manager,
            transport,
            circuit_breaker,
            explicit_model,
            model,
            fallback_targets,
            lineage,
            working_dir,
            trace_id,
            cancel,
            inner: std::sync::OnceLock::new(),
        }
    }

    fn resolve(&self) -> Option<&Arc<dyn CompactionSummarizer>> {
        if self.cancel.is_cancelled() {
            return None;
        }
        self.inner
            .get_or_init(|| {
                let tenant = self
                    .client
                    .tenant_id()
                    .map(|id| id.to_string())
                    .unwrap_or_default();
                let config_dir = if self.data_root.join("config").is_dir() {
                    self.data_root.join("config")
                } else {
                    self.data_root.clone()
                };
                let resolver = StorageProviderResolver::for_storage_client(
                    Arc::clone(&self.client),
                    config_dir,
                )
                .with_aa_cache_root(self.data_root.clone())
                .with_oauth_manager(Arc::clone(&self.oauth_manager));
                let explicit_candidate = self.explicit_model.as_deref().and_then(|explicit| {
                    let lookup = RouteLookup {
                        tenant_id: tenant.clone(),
                        ..RouteLookup::for_model(self.owner_user_id, explicit)
                    };
                    resolver
                        .resolve_all(&lookup)
                        .ok()
                        .filter(|routes| !routes.is_empty())
                        .map(|routes| (explicit.to_owned(), routes))
                });
                let cheap_candidates = if explicit_candidate.is_some() {
                    Vec::new()
                } else {
                    resolver
                        .resolve_cheap_compaction_candidates_vs_main_with_health(
                            self.owner_user_id,
                            &tenant,
                            Some(&self.model),
                            Some(&self.circuit_breaker),
                        )
                        .ok()
                        .unwrap_or_default()
                };
                let capped_fallbacks: Vec<WireEndpointTarget> = self
                    .fallback_targets
                    .iter()
                    .map(|t| {
                        let mut capped = t.clone();
                        capped.max_tokens =
                            super::super::ledger_runtime::compaction_target_max_tokens(
                                Some(capped.max_tokens),
                                capped.inference_profile.as_ref(),
                            );
                        capped
                    })
                    .collect();
                let mut routes_map: HashMap<String, Vec<WireEndpointTarget>> = HashMap::new();
                let mut ordered_models: Vec<String> = Vec::new();
                let push_routes = |model_id: String,
                                   routes: Vec<super::super::provider_routing::ResolvedProviderRoute>,
                                   routes_map: &mut HashMap<String, Vec<WireEndpointTarget>>,
                                   ordered_models: &mut Vec<String>| {
                    let targets: Vec<WireEndpointTarget> = routes
                        .into_iter()
                        .map(|route| {
                            let cap = super::super::ledger_runtime::compaction_target_max_tokens(
                                route.max_output_tokens,
                                route.inference_profile.as_ref(),
                            );
                            WireEndpointTarget::from_resolved_for_compaction(route, cap)
                        })
                        .collect();
                    if !targets.is_empty() && !routes_map.contains_key(&model_id) {
                        routes_map.insert(model_id.clone(), targets);
                        ordered_models.push(model_id);
                    }
                };
                if let Some((explicit_model, routes)) = explicit_candidate {
                    push_routes(explicit_model, routes, &mut routes_map, &mut ordered_models);
                }
                let had_cheap_candidates = !cheap_candidates.is_empty();
                for (cheap_model, routes) in cheap_candidates {
                    push_routes(cheap_model, routes, &mut routes_map, &mut ordered_models);
                }
                let q = json!({
                    "owner_user_id": self.owner_user_id,
                    "tenant_id": tenant,
                });
                let authority_doc = self
                    .client
                    .query("model_routing.get", q.as_object(), None, None)
                    .ok()
                    .and_then(|row| row.get("document").cloned());
                let compiled_auth_opt = authority_doc.as_ref().and_then(|doc| {
                    tofu_model_routing::selection::CompiledAuthority::from_normalized(doc.clone())
                        .ok()
                });
                let main_market_price = compiled_auth_opt
                    .as_ref()
                    .and_then(|auth| resolve_model_market_weighted_price(auth, &self.model, None))
                    .or_else(|| {
                        super::super::cost::lookup_model_pricing(&self.model, None)
                            .map(|p| 0.85 * p.input_per_million + 0.15 * p.output_per_million)
                    })
                    .filter(|&p| p > 0.0);
                let main_is_cheap_tagged = compiled_auth_opt
                    .as_ref()
                    .is_some_and(|auth| model_has_cheap_capability(auth, &self.model, None));
                let main_is_expensive_flagship =
                    main_market_price.is_some() && !main_is_cheap_tagged;
                let allow_self_compaction = self.explicit_model.as_deref()
                    == Some(self.model.as_str())
                    || !main_is_expensive_flagship;

                let main_is_healthy = !capped_fallbacks.is_empty()
                    && self
                        .circuit_breaker
                        .has_available_target_for_owner(self.owner_user_id, &capped_fallbacks);
                // When no strictly cheaper model exists and the main model is
                // itself cheap/free (or unpriced) and healthy, keep it ahead of
                // broader catalog fallbacks so we never upgrade to a pricier
                // model. Expensive flagship models (e.g. `gpt-6.3-astra`) never
                // self-compact at 0% cache hit; when no strictly cheaper healthy
                // summarizer exists, the ledger degrades to zero-cost
                // deterministic episode sealing (`fallback_deterministic: true`).
                if !had_cheap_candidates
                    && allow_self_compaction
                    && main_is_healthy
                    && !routes_map.contains_key(&self.model)
                {
                    routes_map.insert(self.model.clone(), capped_fallbacks.clone());
                    ordered_models.push(self.model.clone());
                }
                if let Some(doc) = authority_doc.as_ref() {
                    let exclude = ordered_models
                        .first()
                        .map(String::as_str)
                        .unwrap_or(self.model.as_str());
                    let mut extra =
                        super::super::supply_broker::resolve_healthy_fallback_models(
                            &resolver,
                            doc,
                            self.owner_user_id,
                            &tenant,
                            exclude,
                            "",
                            None,
                            true,
                            vec!["text".to_owned()],
                            2048,
                            &self.circuit_breaker,
                        );
                    // Enforce strict savings ceiling on extra compaction
                    // fallbacks so a cheap/flash model never upgrades
                    // compaction onto a flagship subscription route.
                    extra.retain(|fb| {
                        if fb.model_id == self.model {
                            return false;
                        }
                        if let Some(main_p) = main_market_price {
                            let fb_price = compiled_auth_opt
                                .as_ref()
                                .and_then(|auth| {
                                    resolve_model_market_weighted_price(auth, &fb.model_id, None)
                                })
                                .or_else(|| {
                                    super::super::cost::lookup_model_pricing(&fb.model_id, None)
                                        .map(|p| {
                                            0.85 * p.input_per_million + 0.15 * p.output_per_million
                                        })
                                });
                            return fb_price.is_some_and(|p| p < main_p);
                        }
                        true
                    });
                    for fb in &mut extra {
                        for target in &mut fb.targets {
                            target.max_tokens =
                                super::super::ledger_runtime::compaction_target_max_tokens(
                                    Some(target.max_tokens),
                                    target.inference_profile.as_ref(),
                                );
                        }
                    }
                    let added = super::super::supply_broker::extend_routes_with_fallbacks(
                        &mut routes_map,
                        extra,
                    );
                    ordered_models.extend(added);
                }
                if allow_self_compaction
                    && !capped_fallbacks.is_empty()
                    && !routes_map.contains_key(&self.model)
                {
                    routes_map.insert(self.model.clone(), capped_fallbacks);
                    ordered_models.push(self.model.clone());
                }
                let summary_model = ordered_models.first().cloned()?;
                let fallback_models: Vec<String> = ordered_models.into_iter().skip(1).collect();
                let summary_provider = Arc::new(ResilientStreamingProvider {
                    routes: routes_map,
                    transport: Arc::clone(&self.transport),
                    retry: RetryBackoffConfig {
                        max_retries_per_endpoint: 0,
                        max_total_attempts: 4,
                        ..RetryBackoffConfig::default()
                    },
                    temperature: None,
                    tools: None,
                    // Background L2/L3 JSON sealing minimizes/disables reasoning
                    // independently per concrete target via
                    // `reasoning::adapt_request_for_profile` and uses an isolated
                    // compaction lineage so it never thrashes the main
                    // conversation's KV prompt-cache affinity.
                    reasoning: Some(super::super::ledger_runtime::compaction_minimal_reasoning()),
                    lineage: if self.lineage.is_empty() {
                        String::new()
                    } else {
                        format!("{}:compaction", self.lineage)
                    },
                    working_dir: self.working_dir.clone(),
                    trace_id: format!("{}-ledger-compaction", self.trace_id),
                    sleep_fn: None,
                    circuit_breaker: Some(Arc::clone(&self.circuit_breaker)),
                    wire_extras: None,
                    oauth_manager: Some(Arc::clone(&self.oauth_manager)),
                    owner_user_id: self.owner_user_id,
                    lazy_fallback_routes: None,
                });
                let owner = self.owner_user_id;
                let usage_client = Arc::clone(&self.client);
                let usage_conv = self.lineage.clone();
                let usage_task = self.trace_id.clone();
                let summarizer = ProviderCompactionSummarizer::new(summary_provider, summary_model)
                    .with_fallback_models(fallback_models)
                    .with_cancel(self.cancel.clone())
                    .with_usage_hook(Arc::new(move |used_model, usage| {
                        let counts = super::super::cost::extract_usage_counts(usage);
                        let cost_usd =
                            super::super::cost::estimate_raw_usage_cost_usd(used_model, usage);
                        let ts_ms = now_unix_ms();
                        let nonce = super::random_hex(8);
                        // Persist background compaction spend durably with full cache-token
                        // and USD cost accounting via the unified pricing authority.
                        let record_key = format!("u{owner}:{usage_conv}:{ts_ms}:{nonce}");
                        let put_payload = json!({
                            "namespace": "compaction_usage_v1",
                            "key": record_key,
                            "value": {
                                "ownerUserId": owner,
                                "conversationId": usage_conv,
                                "taskId": usage_task,
                                "model": used_model,
                                "promptTokens": counts.input_tokens,
                                "completionTokens": counts.output_tokens,
                                "cacheReadTokens": counts.cache_read_tokens,
                                "cacheWriteTokens": counts.cache_write_tokens,
                                "thinkingTokens": counts.thinking_tokens,
                                "costUsd": cost_usd,
                                "recordedAtMs": ts_ms,
                            },
                        });
                        let cmd_id = format!("compaction-usage:{usage_task}:{ts_ms}:{nonce}");
                        if let Err(err) = usage_client.command(
                            "record.put",
                            put_payload.as_object(),
                            Some(&cmd_id),
                            None,
                        ) {
                            eprintln!(
                                "[compaction-usage] failed recording usage task={usage_task} model={used_model}: {err}"
                            );
                        }
                    }));
                Some(Arc::new(summarizer) as Arc<dyn CompactionSummarizer>)
            })
            .as_ref()
    }
}

impl CompactionSummarizer for LazyCompactionSummarizer {
    fn summarize_episode(&self, prompt: &str, covered: (u64, u64)) -> Option<Value> {
        self.resolve()?.summarize_episode(prompt, covered)
    }

    fn summarize_era(&self, prompt: &str, covered: (u64, u64)) -> Option<Value> {
        self.resolve()?.summarize_era(prompt, covered)
    }
}

pub(super) fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn archive_matches_completed_checkpoint(
    record: &Value,
    archive_id: &str,
    turn_id: &str,
    source_attempt_id: &str,
) -> bool {
    let Some(archive) = record.get("archive").and_then(Value::as_object) else {
        return false;
    };
    if archive.get("resultStatus").and_then(Value::as_str) != Some("completed") {
        return false;
    }
    if let Some(receipt) = archive.get("receipt").and_then(Value::as_object) {
        if let Some(att) = receipt
            .get("attemptId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if att != source_attempt_id {
                return false;
            }
        }
        if let Some(turn) = receipt
            .get("turnId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if !turn_id.is_empty() && turn != turn_id {
                return false;
            }
        }
    } else if let Some(suffix) = archive_id.strip_prefix("ckpt-") {
        // Without a receipt body (e.g. minimal mock), never let an inherited
        // `ckpt-<other_attempt>` ID pass as a checkpoint for `source_attempt_id`.
        if suffix != source_attempt_id {
            return false;
        }
    }
    true
}

fn locate_source_checkpoint_archive(
    client: &StorageV2Client,
    owner_user_id: u64,
    conversation_id: &str,
    turn_id: &str,
    source_attempt_id: &str,
    attempt_config: &Map<String, Value>,
) -> Option<String> {
    if source_attempt_id.is_empty() {
        return None;
    }
    let default_id = format!("ckpt-{source_attempt_id}");
    // 1. Explicit archive ID in config, if supplied. Verify it actually exists,
    // is `completed`, and belongs to `(turn_id, source_attempt_id)` so a stale,
    // forged, or inherited grandparent `_checkpointArchiveId` cannot shadow the
    // real lookup or fabricate `has_completed_checkpoint = true`.
    for key in ["checkpointArchiveId", "_checkpointArchiveId"] {
        if let Some(id) = attempt_config
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if let Ok(record) = read_checkpoint_archive(client, owner_user_id, conversation_id, id)
            {
                if archive_matches_completed_checkpoint(&record, id, turn_id, source_attempt_id) {
                    return Some(id.to_owned());
                }
            }
        }
    }
    // 2. Deterministic convention `ckpt-{source_attempt_id}`.
    if let Ok(record) = read_checkpoint_archive(client, owner_user_id, conversation_id, &default_id)
    {
        if archive_matches_completed_checkpoint(&record, &default_id, turn_id, source_attempt_id) {
            return Some(default_id);
        }
    }
    // 3. Fallback scan of completed checkpoints for the source Attempt.
    // `compaction_archive.list` returns `{"archives": [ { "id", "convId",
    // "trigger", "taskId", "resultStatus", .. } ]}` with no nested receipt
    // object; match by the deterministic `ckpt-{source_attempt_id}` id or its
    // `conversation-attempt:{source_attempt_id}` taskId (plus legacy nested
    // receipt rows if present).
    let listed = list_compaction_archives(client, owner_user_id, conversation_id).ok()?;
    let rows = listed
        .get("archives")
        .and_then(Value::as_array)
        .or_else(|| listed.as_array())?;
    let expected_task_id = format!("conversation-attempt:{source_attempt_id}");
    rows.iter().rev().find_map(|row| {
        if row.get("resultStatus").and_then(Value::as_str) != Some("completed") {
            return None;
        }
        let id = row
            .get("id")
            .or_else(|| row.get("archiveId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?;
        let top_level_match = row.get("trigger").and_then(Value::as_str) == Some("checkpoint")
            && (id == default_id
                || row.get("taskId").and_then(Value::as_str) == Some(expected_task_id.as_str()));
        let receipt_match = row.get("receipt").is_some_and(|receipt| {
            receipt.get("trigger").and_then(Value::as_str) == Some("checkpoint")
                && receipt.get("attemptId").and_then(Value::as_str) == Some(source_attempt_id)
                && (turn_id.is_empty()
                    || receipt.get("turnId").and_then(Value::as_str) == Some(turn_id))
        });
        (top_level_match || receipt_match).then(|| id.to_owned())
    })
}

pub(super) fn load_adopted_checkpoint(
    client: &StorageV2Client,
    identity: &StorageIdentity,
    claim: &WorkerClaim,
    config: &Map<String, Value>,
) -> Result<AdoptedRecoveryView, (String, String)> {
    let source_id = config
        .get("_resumeSource")
        .and_then(|source| source["attemptId"].as_str())
        .unwrap_or_default();
    let archive_id = locate_source_checkpoint_archive(
        client,
        identity.owner_user_id,
        &identity.conversation_id,
        &identity.turn_id,
        source_id,
        config,
    )
    .ok_or_else(|| {
        (
            "checkpoint_not_found".to_owned(),
            "The source Attempt has no completed checkpoint".to_owned(),
        )
    })?;
    verify_and_adopt_checkpoint(
        client,
        &AdoptRecoveryRequest {
            owner_user_id: identity.owner_user_id,
            conversation_id: identity.conversation_id.clone(),
            turn_id: identity.turn_id.clone(),
            successor_attempt_id: identity.attempt_id.clone(),
            successor_task_id: identity.task_id.clone(),
            claim: claim.clone(),
            archive_id,
            expectations: CheckpointPolicyExpectations {
                forbid_uncertain_effects: true,
                ..Default::default()
            },
            now_ms: now_unix_ms(),
        },
    )
    .map_err(|err| (err.code.as_str().to_owned(), err.detail))
}

pub(super) fn is_attended_checkpoint_recovery(
    attempt: &Value,
    config: &Map<String, Value>,
) -> bool {
    let marker = match attempt["operation"].as_str() {
        Some("continue") => "_attendedCheckpointContinue",
        Some("checkpoint_resume") => "_attendedCheckpointRewind",
        Some("answer_guidance") => "_attendedLateGuidance",
        _ => return false,
    };
    config.get(marker) == Some(&Value::Bool(true))
}

/// Match every durable model entry to an explicit, paid result receipt. A
/// crash between entry and receipt stands down even with an older checkpoint.
/// Two session-owned shapes are not missing receipts: the routine
/// `delta_reset(discard=false)` `announce_tools` emits after a round's
/// receipt (presentation only), and a trailing round `settle_stopped`
/// closed as `aborted` (a cancelled call the session settled stopped
/// without marking usage incomplete). A discarded partial stream
#[derive(Debug, Clone, PartialEq, Eq)]
enum AttendedUsageRefusal {
    RoundSequenceMismatch { expected: u32, got: Option<u64> },
    OverlappingRoundStart { pending: u32, got: u32 },
    UnexpectedUsageReceipt,
    UsageReceiptMismatch { expected_round: u32 },
    MissingUsageModel,
    EmptyUsageCounts,
    InvalidEstimatedCost,
    DiscardedPartialStream,
    ResetDisallowed(&'static str),
    UnclosedTrailingRound { round: u32 },
    NoPaidRounds,
}

/// Match every durable model entry to an explicit, paid result receipt. A
/// crash between entry and receipt stands down even with an older checkpoint.
/// Three session-owned shapes are not missing receipts:
/// 1. The routine `delta_reset(discard=false)` `announce_tools` emits after a
///    round's receipt (presentation only).
/// 2. A trailing round `settle_stopped` closed as `aborted` (a cancelled call
///    the session settled stopped without marking usage incomplete).
/// 3. A trailing round `settle_failed` closed as `error` with zero emitted
///    deltas or tools and a terminal `done` carrying a provably pre-response
///    rejection kind (such as `ratelimit`, `quota`, `permission`, `oauth_reauth`,
///    `not_found`, `bad_request`, `context_limit`, `network`, or
///    `upstream_error` without `delivery_unknown`).
///
/// A discarded partial stream (`discard=true`), a fallback/retry reset, an
/// unsettled/crashed failed trailing round (no terminal `done`), or a
/// mid-stream/ambiguous failure (`premature_close`, `timeout`, `abnormal_stop`,
/// `delivery_unknown`) all still refuse.
fn is_provably_unbilled_terminal_error(event: &Value) -> bool {
    if event["finishReason"].as_str() != Some("error") {
        return false;
    }
    let Some(error) = event.get("error").and_then(Value::as_object) else {
        return false;
    };
    let Some(kind) = error.get("kind").and_then(Value::as_str) else {
        return false;
    };
    let detail = error
        .get("detail")
        .or_else(|| error.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("");
    crate::engine::delivery_fence::is_provably_unbilled_terminal_error(kind, detail)
}

fn attended_checkpoint_usage_checked(
    events: &[Value],
) -> Result<TurnUsageTotals, AttendedUsageRefusal> {
    let mut usage = TurnUsageTotals::default();
    let mut pending: Option<u32> = None;
    let mut pending_had_output_or_tools = false;
    let mut pending_failed_unbilled: Option<u32> = None;
    for row in events {
        let event = row.get("event").unwrap_or(row);
        match event["type"].as_str() {
            Some("round_start") => {
                if let Some(failed_round) = pending_failed_unbilled {
                    return Err(AttendedUsageRefusal::UnclosedTrailingRound {
                        round: failed_round,
                    });
                }
                let raw = event["roundNum"].as_u64();
                let expected = usage.rounds.checked_add(1).ok_or(
                    AttendedUsageRefusal::RoundSequenceMismatch {
                        expected: usage.rounds,
                        got: raw,
                    },
                )?;
                let round = raw
                    .and_then(|v| u32::try_from(v).ok())
                    .ok_or(AttendedUsageRefusal::RoundSequenceMismatch { expected, got: raw })?;
                if round != expected {
                    return Err(AttendedUsageRefusal::RoundSequenceMismatch { expected, got: raw });
                }
                if let Some(prev) = pending.replace(round) {
                    return Err(AttendedUsageRefusal::OverlappingRoundStart {
                        pending: prev,
                        got: round,
                    });
                }
                pending_had_output_or_tools = false;
            }
            Some("delta" | "tool_start" | "tool_complete") => {
                if pending.is_some() {
                    pending_had_output_or_tools = true;
                }
            }
            Some("round_usage") => {
                let round = pending
                    .take()
                    .ok_or(AttendedUsageRefusal::UnexpectedUsageReceipt)?;
                pending_had_output_or_tools = false;
                if event["roundNum"] != round || event["tag"] != format!("R{round}") {
                    return Err(AttendedUsageRefusal::UsageReceiptMismatch {
                        expected_round: round,
                    });
                }
                let model = event["model"]
                    .as_str()
                    .filter(|name| !name.is_empty())
                    .ok_or(AttendedUsageRefusal::MissingUsageModel)?;
                let counts = super::super::cost::extract_usage_counts(&event["usage"]);
                if counts.input_tokens == 0
                    && counts.output_tokens == 0
                    && counts.cache_read_tokens == 0
                {
                    return Err(AttendedUsageRefusal::EmptyUsageCounts);
                }
                let paid = event["usage"]["estimated_cost_usd"]
                    .as_f64()
                    .filter(|amount| amount.is_finite() && *amount >= 0.0)
                    .ok_or(AttendedUsageRefusal::InvalidEstimatedCost)?;
                let cumulative = usage.estimated_cost_usd + paid;
                let tag =
                    event["tag"]
                        .as_str()
                        .ok_or(AttendedUsageRefusal::UsageReceiptMismatch {
                            expected_round: round,
                        })?;
                usage.record_round(round, model, tag, &event["usage"]);
                usage.estimated_cost_usd = cumulative;
            }
            Some("round_end") => {
                if pending.is_some_and(|round| event["roundNum"].as_u64() == Some(u64::from(round)))
                {
                    if event["reason"] == "aborted" {
                        pending = None;
                        pending_had_output_or_tools = false;
                    } else if event["reason"] == "error" && !pending_had_output_or_tools {
                        pending_failed_unbilled = pending.take();
                    }
                }
            }
            Some("done") => {
                if pending_failed_unbilled.is_some() && is_provably_unbilled_terminal_error(event) {
                    pending_failed_unbilled = None;
                }
            }
            Some("delta_reset") => {
                if event["discard"] == Value::Bool(true) {
                    return Err(AttendedUsageRefusal::DiscardedPartialStream);
                }
            }
            Some("model_fallback") => {
                return Err(AttendedUsageRefusal::ResetDisallowed("model_fallback"));
            }
            Some("retry_reset") => {
                return Err(AttendedUsageRefusal::ResetDisallowed("retry_reset"));
            }
            _ => {}
        }
    }
    if let Some(round) = pending.or(pending_failed_unbilled) {
        return Err(AttendedUsageRefusal::UnclosedTrailingRound { round });
    }
    if usage.rounds == 0 {
        return Err(AttendedUsageRefusal::NoPaidRounds);
    }
    Ok(usage)
}

fn attended_checkpoint_usage(events: &[Value]) -> Option<TurnUsageTotals> {
    attended_checkpoint_usage_checked(events).ok()
}

pub(super) fn attended_recovery_usage(checkpoint: &AdoptedRecoveryView) -> Option<TurnUsageTotals> {
    if let Some(guidance) = &checkpoint.guidance {
        let event = &guidance.paid_usage;
        let mut verified = TurnUsageTotals::default();
        verified.record_round(1, event["model"].as_str()?, "R1", &event["usage"]);
        verified.estimated_cost_usd = event["usage"]["estimated_cost_usd"].as_f64()?;
        // Preserve multi-hop projection accounting and original round metadata
        // when the durable Turn projection already encompasses the verified
        // guidance round.
        if checkpoint.prior_usage.rounds >= verified.rounds
            && checkpoint.prior_usage.input_tokens >= verified.input_tokens
            && checkpoint.prior_usage.output_tokens >= verified.output_tokens
        {
            return Some(checkpoint.prior_usage.clone());
        }
        return Some(verified);
    }
    let verified = attended_checkpoint_usage(&checkpoint.source_events)?;
    // Fail-closed audit of the immediate source Attempt passed. Prefer the
    // durable Turn projection when it matches (single-hop) or extends
    // (multi-hop) the verified source usage, preserving earlier-hop lineage,
    // original request timestamps, frozen cost quotes, and `lastRoundUsage`.
    let proj = &checkpoint.prior_usage;
    let proj_matches_or_extends = if checkpoint.lineage.source_inherits_working_view {
        proj.rounds >= verified.rounds
            && proj.input_tokens >= verified.input_tokens
            && proj.output_tokens >= verified.output_tokens
    } else {
        proj.rounds == verified.rounds
            && proj.input_tokens == verified.input_tokens
            && proj.output_tokens == verified.output_tokens
    };
    if proj_matches_or_extends {
        Some(proj.clone())
    } else {
        Some(verified)
    }
}

fn load_owned_reference(
    client: &StorageV2Client,
    owner: u64,
    id: &str,
) -> Result<Option<tofu_business_domains::conv_ref::reference::ConversationReference>, String> {
    use tofu_business_domains::conv_ref::reference::{read_reference, ReadError};
    match read_reference(id, false, |window, before| {
        let mut payload = json!({
            "user_id":owner,"conv_id":id,"derive_messages":true,"message_window":window,
        });
        if let Some(before) = before {
            payload["before_sequence"] = json!(before);
        }
        client.query("conversation.get", payload.as_object(), None, None)
    }) {
        Ok(reference) => Ok(reference),
        Err(ReadError::Storage(error))
            if matches!(
                error.code.as_str(),
                "database_not_found" | "database_forbidden"
            ) =>
        {
            Ok(None)
        }
        Err(_) => Err("Could not read a consistent owned conversation reference".into()),
    }
}

fn load_owned_document(
    client: &StorageV2Client,
    owner_user_id: u64,
    id: &str,
    digest: &str,
) -> Result<Option<String>, String> {
    use tofu_contracts::document_attachments::document_projection;

    let invalid = || "Could not read a consistent owned document attachment".to_owned();
    let mut offset = 0;
    let mut revision = None;
    let mut text = String::new();
    loop {
        // A single page row stays within the existing knowledge response
        // limit even for the largest validated chunk.
        let payload = json!({"user_id":owner_user_id,"document_id":id,"offset":offset,"limit":1});
        let page = client
            .query(
                "knowledge.document.content",
                payload.as_object(),
                None,
                None,
            )
            .map_err(|_| invalid())?;
        let document = &page["document"];
        if document["scope"] == "draft"
            || document["sha256"] != digest
            || document_projection(id, document).is_none()
        {
            return Ok(None);
        }
        let total = document["chunk_count"].as_u64().ok_or_else(invalid)?;
        let updated = document["updated_at"].as_f64().ok_or_else(invalid)?;
        let proof = (updated, total);
        if *revision.get_or_insert(proof) != proof {
            return Err(invalid());
        }
        let chunk = &page["chunks"][0];
        if chunk["ordinal"].as_u64() != Some(offset) || offset >= total {
            return Err(invalid());
        }
        if offset == 0 {
            let name = document["name"].as_str().ok_or_else(invalid)?;
            text = format!("Attached document: {name:?}\n");
        }
        text.push('\n');
        text.push_str(chunk["content"].as_str().ok_or_else(invalid)?);
        offset += 1;
        if offset == total {
            return Ok(Some(text));
        }
    }
}

enum MainLanePrefetch {
    Loaded {
        prev_by_id: HashMap<String, String>,
        rows_by_id: HashMap<String, Value>,
    },
    Unsupported,
    Failed(String),
}

fn prefetch_main_lane_context(
    client: &StorageV2Client,
    owner_user_id: u64,
    conversation_id: &str,
    anchor_turn_id: &str,
) -> MainLanePrefetch {
    let mut prev_by_id: HashMap<String, String> = HashMap::new();
    let mut rows_by_id: HashMap<String, Value> = HashMap::new();
    let mut last_turn_id: Option<String> = None;
    let mut after_turn_id: Option<String> = None;
    let mut visited_pages = HashSet::new();
    loop {
        let mut payload = json!({
            "user_id": owner_user_id,
            "conversation_id": conversation_id,
            "turn_id": anchor_turn_id,
            "replay": false,
        });
        if let Some(cursor_id) = &after_turn_id {
            payload["after_turn_id"] = json!(cursor_id);
        }
        let context = match client.query("turn.context.read", payload.as_object(), None, None) {
            Ok(context) => context,
            Err(err) => {
                if matches!(
                    err.code.as_str(),
                    "database_protocol_error" | "unsupported_operation"
                ) {
                    return MainLanePrefetch::Unsupported;
                }
                return MainLanePrefetch::Failed(format!("{}: {}", err.code, err.message));
            }
        };
        if context.get("supported") != Some(&Value::Bool(true)) {
            return MainLanePrefetch::Unsupported;
        }
        if let Some(rows) = context.get("turns").and_then(Value::as_array) {
            for row in rows {
                // Paged turns arrive as {"pagedTurn": head}: record their
                // ordinal predecessor link from the head's turnId, while still
                // omitting them from `rows_by_id` so full `turn.get` hydrates
                // untruncated content and attachments.
                let (turn_id, full_row) = if let Some(paged) = row.get("pagedTurn") {
                    (paged.get("turnId").and_then(Value::as_str), None)
                } else {
                    (row.get("turnId").and_then(Value::as_str), Some(row))
                };
                let Some(id) = turn_id.filter(|s| !s.is_empty()) else {
                    continue;
                };
                if let Some(prev) = last_turn_id.as_ref() {
                    if prev != id {
                        prev_by_id.insert(id.to_owned(), prev.clone());
                    }
                }
                if let Some(full) = full_row {
                    rows_by_id.insert(id.to_owned(), full.clone());
                }
                last_turn_id = Some(id.to_owned());
            }
        }
        match context
            .get("nextTurnId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            Some(next) if visited_pages.insert(next.to_owned()) => {
                after_turn_id = Some(next.to_owned());
            }
            _ => {
                return MainLanePrefetch::Loaded {
                    prev_by_id,
                    rows_by_id,
                };
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn hydrate_turn_row(
    client: &StorageV2Client,
    owner_user_id: u64,
    conversation_id: &str,
    parent_id: &str,
    parent: &Value,
    submitted_parent: Option<&str>,
    load_references: bool,
    references: &mut HashMap<
        String,
        Option<tofu_business_domains::conv_ref::reference::ConversationReference>,
    >,
    documents: &mut HashMap<(String, String), Option<String>>,
) -> Result<(Option<Message>, bool), String> {
    let actor = parent.get("actor").and_then(Value::as_str).unwrap_or("");
    let projection = parent["projection"].as_object();
    let content = projection
        .and_then(|p| p.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut formatted = content.to_owned();
    let mut stop_at_fresh_boundary = false;
    if actor == "human" && parent["kind"] == "plan_execution" {
        let handoff = &parent["projection"]["planExecution"];
        formatted = tofu_core_utils::turn_contracts::plan_execution_model_prompt(handoff)
            .map_err(|error| error.to_string())?;
        if submitted_parent == Some(parent_id) && handoff["contextMode"] == "fresh" {
            stop_at_fresh_boundary = true;
        }
    } else if actor == "human" {
        if let Some(intent_doc) = projection
            .and_then(|p| p.get("turnIntent"))
            .filter(|v| v.is_object())
        {
            formatted = tofu_core_utils::turn_intent::turn_intent_model_prompt(intent_doc, content)
                .map_err(|error| error.to_string())?;
        }
    }
    if tofu_contracts::coordinator_report::is_report_turn(parent) {
        return Ok((None, stop_at_fresh_boundary));
    }
    let mut images = Vec::new();
    let mut videos = Vec::new();
    if let Some(projection) = projection.filter(|_| actor == "human") {
        use tofu_tasks::message_builder::{format_conversation_references, format_reply_quotes};
        if !formatted.is_empty() {
            formatted = format_reply_quotes(projection, &formatted);
        }
        let ids = projection
            .get("convRefs")
            .and_then(Value::as_array)
            .filter(|ids| !ids.is_empty());
        if ids.is_some() && !load_references && submitted_parent == Some(parent_id) {
            return Err(
                "Conversation reference scope is unavailable for the submitted Turn".into(),
            );
        }
        if let Some(ids) = ids.filter(|_| load_references) {
            let mut selected = Vec::with_capacity(ids.len());
            for entry in ids {
                let id = entry["id"]
                    .as_str()
                    .filter(|id| !id.is_empty() && *id != conversation_id)
                    .ok_or("Invalid owned conversation reference")?;
                use std::collections::hash_map::Entry;
                let reference = match references.entry(id.to_owned()) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => {
                        entry.insert(load_owned_reference(client, owner_user_id, id)?)
                    }
                };
                match reference {
                    Some(reference) => selected.push(json!({
                        "id":id, "title":reference.title, "text":reference.text,
                    })),
                    None if submitted_parent == Some(parent_id) => {
                        return Err(
                            "A submitted conversation reference is no longer available".into()
                        );
                    }
                    None => selected.push(json!({
                        "id":id, "title":entry["title"], "text":"The referenced conversation is no longer available.",
                    })),
                }
            }
            formatted = format_conversation_references(&selected, &formatted);
        }
        if let Some(attachments) = projection.get("attachments").and_then(Value::as_array) {
            use std::collections::hash_map::Entry;
            use tofu_contracts::document_attachments::retained_document_digest;
            for entry in attachments
                .iter()
                .filter(|entry| entry["kind"] == "document")
            {
                let Some(digest) = retained_document_digest(entry) else {
                    continue;
                };
                let id = entry["attachmentId"]
                    .as_str()
                    .ok_or("Invalid document attachment")?;
                let document = match documents.entry((id.to_owned(), digest.to_owned())) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => {
                        entry.insert(load_owned_document(client, owner_user_id, id, digest)?)
                    }
                };
                if !formatted.is_empty() {
                    formatted.push_str("\n\n");
                }
                match document {
                    Some(text) => formatted.push_str(text),
                    None if submitted_parent == Some(parent_id) => {
                        return Err("A submitted document attachment is no longer available".into());
                    }
                    None => {
                        formatted.push_str("A previously attached document is no longer available.")
                    }
                }
            }
        }
        if let Some(entries) = projection.get("images").and_then(Value::as_array) {
            use tofu_contracts::image_attachments::ImageReference;
            for entry in entries
                .iter()
                .filter(|entry| entry["kind"] == "image" && entry.get("attachmentId").is_some())
            {
                let reference = ImageReference::from_projection(entry)
                    .ok_or("Invalid retained image attachment")?;
                images.push(MessageImage::Reference(reference));
            }
        }
        if let Some(entries) = projection.get("videos").and_then(Value::as_array) {
            use tofu_contracts::video_attachments::VideoReference;
            for entry in entries
                .iter()
                .filter(|entry| entry.get("videoDigest").is_some())
            {
                let reference = VideoReference::from_projection(entry)
                    .ok_or("Invalid retained video attachment")?;
                videos.push(MessageVideo::Reference(reference));
            }
        }
    }
    let message = if !formatted.is_empty() || !images.is_empty() || !videos.is_empty() {
        let role = if matches!(actor, "assistant" | "planner") {
            Role::Assistant
        } else {
            Role::User
        };
        let mut msg = Message::text(role, formatted);
        msg.images = images;
        msg.videos = videos;
        Some(msg)
    } else {
        None
    };
    Ok((message, stop_at_fresh_boundary))
}

/// O(1) trailing-user hydration for ledger-backed turns: avoids O(N)
/// `turn.context.read` pagination across hundreds/thousands of historical turns
/// when the durable context ledger already holds the active history window
/// (or on brand-new Turn 1 where `prefetched_parent` is ordinal 0).
///
/// Returns `Ok(None)` whenever a non-standard boundary (`plan_execution`,
/// legacy `parentTurnId: null` at `ordinal > 0`, missing parent, or explicit
/// `config.messages`) requires falling back to full [`load_initial_messages`].
pub(super) fn load_trailing_user_messages_from_parent(
    client: &StorageV2Client,
    owner_user_id: u64,
    conversation_id: &str,
    turn: &Value,
    config: &Map<String, Value>,
    prefetched_parent: Option<&Value>,
) -> Result<Option<Vec<Message>>, String> {
    if config.get("messages").is_some_and(Value::is_array) {
        return Ok(None);
    }
    let Some(submitted_parent_id) = turn
        .get("parentTurnId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let load_references =
        config.get("_loadOwnedConversationReferences") == Some(&Value::Bool(true));
    let mut references = HashMap::new();
    let mut documents = HashMap::new();
    let mut visited = HashSet::new();
    let mut chain = Vec::new();
    let mut cursor = Some(submitted_parent_id.to_owned());

    while let Some(parent_id) = cursor {
        if chain.len() >= MAX_HISTORY_CHAIN_STEPS || !visited.insert(parent_id.clone()) {
            return Ok(None);
        }
        let parent = if parent_id == submitted_parent_id {
            match prefetched_parent
                .filter(|p| p.get("turnId").and_then(Value::as_str) == Some(submitted_parent_id))
            {
                Some(row) => row.clone(),
                None => {
                    match read_turn_record(client, owner_user_id, conversation_id, &parent_id) {
                        Ok(row) => row,
                        Err(err) => {
                            return Err(format!(
                                "failed reading parent turn {parent_id}: {}",
                                err.message
                            ));
                        }
                    }
                }
            }
        } else {
            match read_turn_record(client, owner_user_id, conversation_id, &parent_id) {
                Ok(row) => row,
                Err(_) => return Ok(None),
            }
        };
        let actor = parent.get("actor").and_then(Value::as_str).unwrap_or("");
        if actor == "human" && parent["kind"] == "plan_execution" {
            return Ok(None);
        }
        let (hydrated, stop_at_fresh_boundary) = hydrate_turn_row(
            client,
            owner_user_id,
            conversation_id,
            &parent_id,
            &parent,
            Some(submitted_parent_id),
            load_references,
            &mut references,
            &mut documents,
        )?;
        if stop_at_fresh_boundary {
            return Ok(None);
        }
        if matches!(actor, "assistant" | "planner") {
            let assistant_settled = hydrated.is_some()
                || parent.get("status").and_then(Value::as_str) == Some("done")
                || parent["projection"]["silent"].as_bool() == Some(true)
                || parent["projection"]["toolRounds"]
                    .as_array()
                    .is_some_and(|rounds| !rounds.is_empty());
            if assistant_settled {
                // Reached the prior settled assistant turn already persisted
                // in the compiled ledger; every newer user turn is in `chain`.
                break;
            }
            // Empty failed/aborted prior assistant turn: keep walking back to
            // recover any user turn whose attempt failed before committing to
            // the ledger (`U2 -> empty failed A2 -> U3`).
        } else if let Some(msg) = hydrated {
            chain.push(msg);
        }
        let parent_ordinal = parent.get("ordinal").and_then(Value::as_u64).unwrap_or(0);
        let explicit_parent = parent
            .get("parentTurnId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        cursor = match explicit_parent {
            Some(next) => Some(next.to_owned()),
            None if parent_ordinal == 0 => None,
            // Legacy null parent at ordinal > 0: fall back to full main-lane walk.
            None => return Ok(None),
        };
    }

    chain.reverse();
    if chain.is_empty() {
        return Ok(None);
    }
    Ok(Some(chain))
}

pub(super) fn load_initial_messages(
    client: &StorageV2Client,
    owner_user_id: u64,
    conversation_id: &str,
    turn: &Value,
    config: &Map<String, Value>,
) -> Result<Vec<Message>, String> {
    if let Some(raw_messages) = config.get("messages") {
        if raw_messages.is_array() {
            return parse_checkpoint_messages(raw_messages).map_err(|e| e.to_string());
        }
    }
    let mut main_prefetch: Option<MainLanePrefetch> = None;
    let target_is_main = turn.get("laneId").and_then(Value::as_str) == Some("main");
    let target_turn_id = turn
        .get("turnId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    if target_is_main {
        if let Some(anchor_id) = target_turn_id {
            main_prefetch = Some(prefetch_main_lane_context(
                client,
                owner_user_id,
                conversation_id,
                anchor_id,
            ));
        }
    }
    let mut chain = Vec::new();
    let mut visited = HashSet::new();
    let mut references = HashMap::new();
    let mut documents = HashMap::new();
    let load_references =
        config.get("_loadOwnedConversationReferences") == Some(&Value::Bool(true));
    let mut cursor = turn
        .get("parentTurnId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if cursor.is_none() && target_is_main {
        if let Some(anchor_id) = target_turn_id {
            if let Some(MainLanePrefetch::Loaded { prev_by_id, .. }) = &main_prefetch {
                cursor = prev_by_id.get(anchor_id).cloned();
            }
        }
    }
    let submitted_parent = cursor.clone();
    let mut prev_child: Option<(String, bool)> =
        target_turn_id.map(|id| (id.to_owned(), target_is_main));
    let mut steps = 0usize;
    while let Some(parent_id) = cursor {
        if steps >= MAX_HISTORY_CHAIN_STEPS
            || chain.len() >= MAX_HISTORY_CHAIN_STEPS
            || !visited.insert(parent_id.clone())
        {
            break;
        }
        steps += 1;
        let prefetched_row = match &mut main_prefetch {
            Some(MainLanePrefetch::Loaded { rows_by_id, .. }) => rows_by_id.remove(&parent_id),
            _ => None,
        };
        let parent = match prefetched_row {
            Some(row) => row,
            None => match read_turn_record(client, owner_user_id, conversation_id, &parent_id) {
                Ok(row) => row,
                Err(err)
                    if matches!(err.code.as_str(), "database_not_found" | "not_found")
                        && submitted_parent.as_deref() != Some(parent_id.as_str())
                        && prev_child.as_ref().is_some_and(|(_, is_main)| *is_main) =>
                {
                    // An older main-lane ancestor was deleted (e.g. via `turn.delete`
                    // or `turn.queue.cancel`). Resume from the surviving main-lane
                    // predecessor instead of failing the Turn; transient errors still fail.
                    let child_id = prev_child
                        .as_ref()
                        .map(|(id, _)| id.clone())
                        .unwrap_or_default();
                    if main_prefetch.is_none() && !child_id.is_empty() {
                        main_prefetch = Some(prefetch_main_lane_context(
                            client,
                            owner_user_id,
                            conversation_id,
                            &child_id,
                        ));
                    }
                    match &main_prefetch {
                        Some(MainLanePrefetch::Loaded { prev_by_id, .. }) => {
                            cursor = prev_by_id.get(&child_id).cloned();
                            prev_child = None;
                            continue;
                        }
                        Some(MainLanePrefetch::Failed(msg)) => {
                            return Err(format!(
                                "failed reading main-lane history before turn {child_id}: {msg}"
                            ));
                        }
                        _ => {
                            return Err(format!(
                                "failed reading parent turn {parent_id}: {}",
                                err.message
                            ));
                        }
                    }
                }
                Err(err) => {
                    return Err(format!(
                        "failed reading parent turn {parent_id}: {}",
                        err.message
                    ));
                }
            },
        };
        let parent_is_main = parent.get("laneId").and_then(Value::as_str) == Some("main");
        let parent_ordinal = parent.get("ordinal").and_then(Value::as_u64).unwrap_or(0);
        let (hydrated, stop_at_fresh_boundary) = hydrate_turn_row(
            client,
            owner_user_id,
            conversation_id,
            &parent_id,
            &parent,
            submitted_parent.as_deref(),
            load_references,
            &mut references,
            &mut documents,
        )?;
        cursor = if stop_at_fresh_boundary {
            None
        } else if let Some(explicit_parent) = parent
            .get("parentTurnId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            Some(explicit_parent.to_owned())
        } else if parent_is_main {
            // Legacy conversations stored follow-up `turn.create_pair` inputs with
            // `parentTurnId: null` even at ordinal > 0. Recover the canonical
            // main-lane predecessor from `turn.context.read` (including when
            // entering the main lane from a branch) and fail loudly if a transient
            // storage error prevented reading that main-lane index.
            if main_prefetch.is_none() && parent_ordinal > 0 {
                main_prefetch = Some(prefetch_main_lane_context(
                    client,
                    owner_user_id,
                    conversation_id,
                    &parent_id,
                ));
            }
            match &main_prefetch {
                Some(MainLanePrefetch::Loaded { prev_by_id, .. }) => {
                    prev_by_id.get(&parent_id).cloned()
                }
                Some(MainLanePrefetch::Failed(msg)) if parent_ordinal > 0 => {
                    return Err(format!(
                        "failed reading main-lane history before turn {parent_id}: {msg}"
                    ));
                }
                _ => None,
            }
        } else {
            None
        };
        prev_child = Some((parent_id.clone(), parent_is_main));
        if let Some(message) = hydrated {
            chain.push(message);
        }
    }
    chain.reverse();
    let mut messages = Vec::new();
    if let Some(system) = config
        .get("systemPrompt")
        .or_else(|| config.get("system_prompt"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        messages.push(Message::text(Role::System, system));
    }
    messages.extend(chain);
    if messages.is_empty() {
        if let Some(prompt) = config
            .get("prompt")
            .or_else(|| config.get("user"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            messages.push(Message::text(Role::User, prompt));
        }
    }
    if messages.is_empty() {
        return Err("Turn has no reconstructible input messages".into());
    }
    Ok(messages)
}

fn sanitize_successor_config(source_config: &Map<String, Value>) -> Value {
    let mut sanitized = super::super::execution_spec::strip_for_successor(source_config);
    if let Some(obj) = sanitized.as_object_mut() {
        let had_synthesized_surface = obj.contains_key("_tool_wire_catalog")
            || obj.contains_key("_executable_tool_catalog")
            || obj.contains_key("_tool_discovery_policy_by_name");
        if had_synthesized_surface {
            for key in [
                "tools",
                "_tool_wire_catalog",
                "_executable_tool_catalog",
                "_tool_search_mode",
                "_tool_discovery_policy_by_name",
                "_programmatic_tool_calling",
                "_force_local_programmatic",
            ] {
                obj.remove(key);
            }
        }
    }
    sanitized
}

pub(super) fn build_lookup_from_config(
    owner_user_id: u64,
    attempt_config: &Map<String, Value>,
    model: &str,
) -> RouteLookup {
    super::super::execution_spec::build_route_lookup(owner_user_id, attempt_config, model)
}

pub(super) fn build_provider_from_config(
    ctx: &ServeContext,
    attempt_config: &Map<String, Value>,
    model: &str,
    fallback_model: Option<&str>,
    conversation_id: &str,
    attempt_id: &str,
) -> Result<ResidentStreamingProvider, String> {
    build_provider_with_context_window(
        ctx,
        attempt_config,
        model,
        fallback_model,
        conversation_id,
        attempt_id,
    )
    .map(|(provider, _)| provider)
}

#[derive(Debug, Clone)]
pub(super) struct StartupFailover {
    pub(super) from_model: String,
    pub(super) to_model: String,
    pub(super) to_provider: String,
    pub(super) reason: String,
}

#[derive(Default)]
pub(super) struct ResidentRouteContext {
    pub(super) window: Option<u64>,
    pub(super) scheduled_quote: Option<scheduled_compaction::Quote>,
    pub(super) model_routing_authority: Option<Value>,
    pub(super) fallback_models: Vec<String>,
    pub(super) model_providers: HashMap<String, Vec<String>>,
    pub(super) model_capabilities: HashMap<String, Vec<String>>,
    pub(super) model_context_windows: HashMap<String, u64>,
    pub(super) model_reasoning_supported: HashMap<String, bool>,
    pub(super) reasoning_active: bool,
    pub(super) startup_failover: Option<StartupFailover>,
}

fn reasoning_request_is_active(reasoning: Option<&Value>) -> bool {
    let Some(req) = reasoning else {
        return false;
    };
    crate::reasoning::capture_intent(req, &Value::Null)
        .map(|intent| !matches!(intent.mode.as_str(), "default" | "off"))
        .unwrap_or(false)
}

fn candidate_reasoning_supported(model: Option<&Value>, offering: &Value) -> Option<bool> {
    let support = offering
        .pointer("/inference_profile/reasoning/support")
        .and_then(Value::as_str)
        .or_else(|| {
            model
                .and_then(|m| m.pointer("/inference_profile/reasoning/support"))
                .and_then(Value::as_str)
        });
    match support {
        Some("supported") => return Some(true),
        Some("unsupported") => return Some(false),
        _ => {}
    }
    let has_thinking = offering
        .get("capabilities")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|c| c.as_str() == Some("thinking")))
        || model
            .and_then(|m| m.get("capabilities"))
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|c| c.as_str() == Some("thinking")));
    has_thinking.then_some(true)
}

pub(super) fn build_provider_with_context_window(
    ctx: &ServeContext,
    attempt_config: &Map<String, Value>,
    model: &str,
    fallback_model: Option<&str>,
    conversation_id: &str,
    attempt_id: &str,
) -> Result<(ResidentStreamingProvider, ResidentRouteContext), String> {
    build_provider_with_routing_store(
        ctx,
        attempt_config,
        model,
        fallback_model,
        conversation_id,
        attempt_id,
        None,
    )
}

fn compiled_authority_cache() -> &'static Mutex<
    HashMap<(PathBuf, u64, String), (u64, Arc<tofu_model_routing::selection::CompiledAuthority>)>,
> {
    static CACHE: std::sync::OnceLock<
        Mutex<
            HashMap<
                (PathBuf, u64, String),
                (u64, Arc<tofu_model_routing::selection::CompiledAuthority>),
            >,
        >,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cached_compiled_authority(
    data_root: &Path,
    owner_user_id: u64,
    tenant_id: &str,
    authority_row: &Value,
) -> Option<Arc<tofu_model_routing::selection::CompiledAuthority>> {
    let doc = authority_row.get("document").unwrap_or(authority_row);
    let revision = authority_row
        .get("revision")
        .and_then(Value::as_u64)
        .or_else(|| doc.get("revision").and_then(Value::as_u64))
        .unwrap_or(0);
    let key = (data_root.to_path_buf(), owner_user_id, tenant_id.to_owned());
    if revision > 0 {
        if let Some((cached_rev, cached_auth)) = compiled_authority_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            if *cached_rev == revision {
                return Some(Arc::clone(cached_auth));
            }
        }
    }
    let compiled = Arc::new(
        tofu_model_routing::selection::CompiledAuthority::from_normalized(doc.clone()).ok()?,
    );
    if revision > 0 {
        compiled_authority_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, (revision, Arc::clone(&compiled)));
    }
    Some(compiled)
}

fn build_zero_secret_probe_target(
    cand: &tofu_model_routing::traversal::CompiledCandidate,
    cand_model_id: &str,
    dialect: super::super::provider_routing::ProviderDialect,
    plan_subscription_ids: &std::collections::BTreeSet<String>,
) -> (String, WireEndpointTarget) {
    let provider_id = cand
        .provider
        .get("provider_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let credential_id = cand
        .credential
        .get("credential_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let account_id = if !cand.subscription_account_id.trim().is_empty() {
        cand.subscription_account_id.trim().to_owned()
    } else {
        let (role, sub_id) = tofu_model_routing::subscriptions::classify_provider(
            &provider_id,
            plan_subscription_ids,
        );
        if matches!(
            role,
            tofu_model_routing::subscriptions::ProviderRole::SubscriptionPrimary
        ) && !credential_id.is_empty()
        {
            sub_id
                .map(|sub| tofu_oauth::accounts::account_id_for_credential(&sub, &credential_id))
                .unwrap_or_default()
        } else {
            String::new()
        }
    };
    let probe = WireEndpointTarget {
        protocol: dialect.to_protocol(),
        base_url: cand
            .connection
            .get("base_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        wire_model_id: cand
            .deployment
            .get("wire_model_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(cand_model_id)
            .to_owned(),
        provider_id: provider_id.clone(),
        credential_id,
        account_id,
        ..WireEndpointTarget::default()
    };
    (provider_id, probe)
}

struct LazyFallbackModelSpec {
    creator_id: Option<String>,
    probe_targets: Vec<WireEndpointTarget>,
}

struct StorageLazyFallbackResolver {
    routing_store: Arc<CachedModelRoutingStore<Arc<StorageV2Client>>>,
    config_dir: PathBuf,
    oauth_manager: Arc<OAuthTokenManager>,
    circuit_breaker: Arc<ProviderCircuitBreaker>,
    owner_user_id: u64,
    tenant_id: String,
    primary_provider_id: String,
    default_max_tokens: u64,
    config_max: Option<u64>,
    specs: HashMap<String, LazyFallbackModelSpec>,
    resolved_cache: Mutex<HashMap<String, Option<Vec<WireEndpointTarget>>>>,
}

impl super::super::provider_wire::LazyFallbackRouteResolver for StorageLazyFallbackResolver {
    fn has_healthy_alternate_model(
        &self,
        current_model: &str,
        circuit_breaker: Option<&ProviderCircuitBreaker>,
        owner_user_id: u64,
    ) -> bool {
        let cb = circuit_breaker.unwrap_or(&self.circuit_breaker);
        let cache = self
            .resolved_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (model_id, spec) in &self.specs {
            if model_id == current_model {
                continue;
            }
            if let Some(resolved_opt) = cache.get(model_id) {
                if resolved_opt.as_ref().is_some_and(|targets| {
                    !targets.is_empty() && cb.has_available_target_for_owner(owner_user_id, targets)
                }) {
                    return true;
                }
                continue;
            }
            if !spec.probe_targets.is_empty()
                && cb.has_available_target_for_owner(owner_user_id, &spec.probe_targets)
            {
                return true;
            }
        }
        false
    }

    fn healthy_providers(
        &self,
        model: &str,
        circuit_breaker: Option<&ProviderCircuitBreaker>,
        owner_user_id: u64,
    ) -> Option<Vec<String>> {
        let spec = self.specs.get(model)?;
        let cb = circuit_breaker.unwrap_or(&self.circuit_breaker);
        if let Some(cached) = self
            .resolved_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(model)
            .cloned()
        {
            return cached.map(|targets| {
                super::super::provider_wire::collect_healthy_providers(
                    &targets,
                    Some(cb),
                    owner_user_id,
                )
            });
        }
        Some(super::super::provider_wire::collect_healthy_providers(
            &spec.probe_targets,
            Some(cb),
            owner_user_id,
        ))
    }

    fn resolve_targets(&self, model: &str) -> Option<Vec<WireEndpointTarget>> {
        let spec = self.specs.get(model)?;
        if let Some(cached) = self
            .resolved_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(model)
            .cloned()
        {
            return cached;
        }
        let resolver = StorageProviderResolver::new(
            Arc::clone(&self.routing_store),
            SecretKeySource::ConfigDir(self.config_dir.clone()),
        )
        .with_oauth_manager(Arc::clone(&self.oauth_manager));
        let mut fb_lookup = RouteLookup::for_model(self.owner_user_id, model);
        fb_lookup.tenant_id = self.tenant_id.clone();
        fb_lookup.creator_id = spec.creator_id.clone();
        let resolved = resolver.resolve_all(&fb_lookup).ok().and_then(|fb_list| {
            let mut fb_targets: Vec<WireEndpointTarget> = fb_list
                .into_iter()
                .map(|fb_resolved| {
                    let mut target =
                        WireEndpointTarget::from_resolved(fb_resolved, self.default_max_tokens);
                    if let Some(max_t) = self.config_max {
                        target.max_tokens = max_t;
                    }
                    target
                })
                .filter(|t| {
                    self.circuit_breaker
                        .state_for_target_for_owner(self.owner_user_id, t)
                        != super::super::provider_wire::CircuitState::Open
                })
                .collect();
            if !self.primary_provider_id.is_empty() {
                fb_targets.sort_by_key(|t| usize::from(t.provider_id == self.primary_provider_id));
            }
            (!fb_targets.is_empty()).then_some(fb_targets)
        });
        self.resolved_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(model.to_owned(), resolved.clone());
        resolved
    }
}

pub(super) fn build_provider_with_routing_store(
    ctx: &ServeContext,
    attempt_config: &Map<String, Value>,
    model: &str,
    fallback_model: Option<&str>,
    conversation_id: &str,
    attempt_id: &str,
    routing_store: Option<Arc<CachedModelRoutingStore<Arc<StorageV2Client>>>>,
) -> Result<(ResidentStreamingProvider, ResidentRouteContext), String> {
    build_provider_with_routing_store_and_health(
        ctx,
        attempt_config,
        model,
        fallback_model,
        conversation_id,
        attempt_id,
        routing_store,
        None,
    )
}

/// True when this attempt is a delegated background Worker (`_delegatedWorkerScope`
/// or `sessionRole == "task_worker_l2"`).
fn is_delegated_worker_attempt(attempt_config: &Map<String, Value>) -> bool {
    attempt_config
        .get(super::super::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY)
        .is_some()
        || attempt_config
            .get("sessionRole")
            .or_else(|| attempt_config.get("session_role"))
            .and_then(Value::as_str)
            .is_some_and(|r| r.eq_ignore_ascii_case("task_worker_l2"))
}

/// True when this attempt is the Router Watchdog monitor session.
fn is_watchdog_attempt(attempt_config: &Map<String, Value>) -> bool {
    attempt_config
        .get("_routerWatchdog")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || attempt_config
            .get("sessionRole")
            .or_else(|| attempt_config.get("session_role"))
            .and_then(Value::as_str)
            .is_some_and(|r| r.eq_ignore_ascii_case("watchdog"))
}

fn attempt_work_class(attempt_config: &Map<String, Value>) -> Option<&str> {
    attempt_config
        .get("workClass")
        .or_else(|| attempt_config.get("work_class"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Whether automatic fallback compilation for this turn should optimize for
/// lowest unit price ahead of model quality/recency. Watchdog, `bulk_free`,
/// and `local_private` workloads opt into cheapest-first ranking; interactive
/// chat and Coordinators preserve quality-and-recency-first failover even when
/// the primary model carries the `"cheap"` catalog capability tag.
fn fallback_prefers_cheap_fast(attempt_config: &Map<String, Value>) -> bool {
    is_watchdog_attempt(attempt_config)
        || attempt_work_class(attempt_config).is_some_and(|wc| {
            wc.eq_ignore_ascii_case("bulk_free") || wc.eq_ignore_ascii_case("local_private")
        })
}

/// Resolve a model's factual input-weighted market price (`0.85*in + 0.15*out`
/// USD/1M), normalizing `$0` subscription overrides to positive `list_pricing`
/// or the static pricing table (`cost::lookup_model_pricing`) so flagship
/// subscriptions (e.g. `oauth_codex` `gpt-6.3-astra`) never masquerade as free.
fn resolve_model_market_weighted_price(
    compiled_auth: &tofu_model_routing::selection::CompiledAuthority,
    model_id: &str,
    creator_hint: Option<&str>,
) -> Option<f64> {
    let model_row = compiled_auth
        .models
        .iter()
        .find(|(mref, _)| {
            (mref.model_id == model_id || model_id.ends_with(&format!("/{}", mref.model_id)))
                && creator_hint.is_none_or(|c| c == mref.creator_id)
        })
        .map(|(mref, val)| (mref, val.as_object()));
    let mut best_positive: Option<f64> = None;
    let mut saw_zero = false;
    if let Some((mref, m_obj)) = model_row {
        if let Some(offs) = compiled_auth.offerings_by_model.get(mref) {
            for off in offs {
                let Some(off_obj) = off.as_object() else {
                    continue;
                };
                if off_obj.get("enabled").and_then(Value::as_bool) == Some(false) {
                    continue;
                }
                if let Some(p) = tofu_model_routing::capability_rank::extract_weighted_usd_price(
                    Some(off_obj),
                    m_obj,
                ) {
                    if p > 0.0 {
                        best_positive = Some(best_positive.map_or(p, |prev| prev.min(p)));
                    } else if off_obj.get("free_tier").and_then(Value::as_bool) == Some(true)
                        || off_obj.get("service_tier").and_then(Value::as_str) == Some("free")
                    {
                        return Some(0.0);
                    } else {
                        saw_zero = true;
                    }
                }
            }
        }
        if let Some(p) = best_positive {
            return Some(p);
        }
        if let Some(p) =
            tofu_model_routing::capability_rank::extract_weighted_usd_price(None, m_obj)
        {
            if p > 0.0 {
                return Some(p);
            }
            saw_zero = true;
        }
    }
    if let Some(pricing) = super::super::cost::lookup_model_pricing(model_id, None) {
        let weighted = 0.85 * pricing.input_per_million + 0.15 * pricing.output_per_million;
        if weighted > 0.0 {
            return Some(weighted);
        }
    }
    saw_zero.then_some(0.0)
}

fn model_has_cheap_capability(
    compiled_auth: &tofu_model_routing::selection::CompiledAuthority,
    model_id: &str,
    creator_hint: Option<&str>,
) -> bool {
    let Some((mref, m_val)) = compiled_auth.models.iter().find(|(mref, _)| {
        (mref.model_id == model_id || model_id.ends_with(&format!("/{}", mref.model_id)))
            && creator_hint.is_none_or(|c| c == mref.creator_id)
    }) else {
        return false;
    };
    if m_val
        .get("capabilities")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|c| c.as_str() == Some("cheap")))
    {
        return true;
    }
    compiled_auth
        .offerings_by_model
        .get(mref)
        .is_some_and(|offs| {
            offs.iter().any(|off| {
                off.get("enabled").and_then(Value::as_bool) != Some(false)
                    && (off.get("free_tier").and_then(Value::as_bool) == Some(true)
                        || off.get("service_tier").and_then(Value::as_str) == Some("free")
                        || off
                            .get("capabilities")
                            .and_then(Value::as_array)
                            .is_some_and(|arr| arr.iter().any(|c| c.as_str() == Some("cheap"))))
            })
        })
}

/// Zero-hyperparameter unsolicited failover cost-tier ceiling for background
/// fan-out workloads (delegated Workers on non-`deep_reasoning` work classes
/// and the Router Watchdog). Prevents a quota exhaustion on cheap/bulk supply
/// (e.g. `opencode_go` `deepseek-v4.1-flash-1214`) from silently promoting
/// dozens of concurrent Workers onto a flagship subscription (`oauth_codex`
/// `gpt-6.3-astra`), letting `execute_job`'s durable supply-recovery successor
/// wait for the exact upstream reset instead.
#[derive(Clone, Debug)]
struct UnsolicitedFailoverCeiling {
    local_only: bool,
    max_market_price: Option<f64>,
    require_cheap_or_free: bool,
}

impl UnsolicitedFailoverCeiling {
    fn resolve(
        attempt_config: &Map<String, Value>,
        compiled_auth: &tofu_model_routing::selection::CompiledAuthority,
        primary_model: &str,
        creator_hint: Option<&str>,
    ) -> Option<Self> {
        let wc = attempt_work_class(attempt_config);
        let is_local_private = wc.is_some_and(|w| w.eq_ignore_ascii_case("local_private"));
        let is_bulk_free = wc.is_some_and(|w| w.eq_ignore_ascii_case("bulk_free"));
        let is_deep_reasoning = wc.is_some_and(|w| w.eq_ignore_ascii_case("deep_reasoning"));
        let is_watchdog = is_watchdog_attempt(attempt_config);
        let is_worker = is_delegated_worker_attempt(attempt_config);
        if !is_watchdog && !is_local_private && !(is_worker && !is_deep_reasoning) {
            return None;
        }
        let primary_price =
            resolve_model_market_weighted_price(compiled_auth, primary_model, creator_hint);
        let primary_is_cheap =
            model_has_cheap_capability(compiled_auth, primary_model, creator_hint);
        Some(Self {
            local_only: is_local_private,
            max_market_price: primary_price.filter(|&p| p > 0.0),
            require_cheap_or_free: is_watchdog
                || is_bulk_free
                || primary_is_cheap
                || primary_price == Some(0.0),
        })
    }

    fn admits_candidate(
        &self,
        cand_model_id: &str,
        cand_provider_id: &str,
        cand_protocol: &str,
        cand_offering: Option<&Map<String, Value>>,
        cand_model_obj: Option<&Map<String, Value>>,
        cand_caps: &[String],
    ) -> bool {
        if self.local_only {
            let base_url = cand_offering
                .and_then(|o| o.get("base_url"))
                .and_then(Value::as_str);
            return cand_protocol.eq_ignore_ascii_case("local_serve")
                || tofu_resource_fabric::supply::is_local_hosted_provider(
                    cand_provider_id,
                    base_url,
                );
        }
        let cand_free_tier = cand_offering.is_some_and(|o| {
            o.get("free_tier").and_then(Value::as_bool) == Some(true)
                || o.get("service_tier").and_then(Value::as_str) == Some("free")
        });
        let cand_price = tofu_model_routing::capability_rank::extract_weighted_usd_price(
            cand_offering,
            cand_model_obj,
        )
        .filter(|&p| p > 0.0 || cand_free_tier)
        .or_else(|| {
            super::super::cost::lookup_model_pricing(cand_model_id, None)
                .map(|p| 0.85 * p.input_per_million + 0.15 * p.output_per_million)
                .filter(|&p| p > 0.0)
        })
        .or_else(|| {
            tofu_model_routing::capability_rank::extract_weighted_usd_price(
                cand_offering,
                cand_model_obj,
            )
        });
        let cand_is_cheap_or_free =
            cand_free_tier || cand_price == Some(0.0) || cand_caps.iter().any(|c| c == "cheap");

        if self.require_cheap_or_free {
            // Cheap/bulk workers and Watchdog may cross-failover to any other
            // cheap/free peer, or to a model priced at or below the primary;
            // they must never silently escalate to a non-cheap flagship model.
            if cand_is_cheap_or_free {
                return true;
            }
            return match (self.max_market_price, cand_price) {
                (Some(max_p), Some(cp)) => cp <= max_p,
                _ => false,
            };
        }

        if let Some(max_p) = self.max_market_price {
            match cand_price {
                Some(cp) if cp > max_p => return false,
                None if !cand_is_cheap_or_free => return false,
                _ => {}
            }
        }
        true
    }
}

/// Derive required media capabilities (`text`, plus `vision` / `video` when
/// the Turn carries image or video inputs) from both explicit admission flags
/// (`hasImages` / `hasVideos`) and inline `attempt_config.messages`.
fn required_turn_media_capabilities(attempt_config: &Map<String, Value>) -> Vec<String> {
    let mut required = vec!["text".to_owned()];
    let mut has_img = attempt_config
        .get("hasImages")
        .or_else(|| attempt_config.get("has_images"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut has_vid = attempt_config
        .get("hasVideos")
        .or_else(|| attempt_config.get("has_videos"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some(raw_msgs) = attempt_config.get("messages").and_then(Value::as_array) {
        if !has_img {
            has_img = raw_msgs.iter().any(|m| {
                !m.get("_isMeta").and_then(Value::as_bool).unwrap_or(false)
                    && (m
                        .get("images")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty())
                        || m.get("_ownedImageRefs")
                            .and_then(Value::as_array)
                            .is_some_and(|a| !a.is_empty()))
            });
        }
        if !has_vid {
            has_vid = raw_msgs.iter().any(|m| {
                !m.get("_isMeta").and_then(Value::as_bool).unwrap_or(false)
                    && (m
                        .get("videos")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty())
                        || m.get("_ownedVideoRefs")
                            .and_then(Value::as_array)
                            .is_some_and(|a| !a.is_empty()))
            });
        }
    }
    if has_img {
        required.push("vision".to_owned());
    }
    if has_vid {
        required.push("video".to_owned());
    }
    required
}

/// Verify that a candidate fallback model's declared capabilities satisfy all
/// non-text media requirements (such as `vision` or `video`). Text-only
/// requirements remain open when a legacy offering omits capability metadata.
fn capabilities_satisfy_required(caps: &[String], required: &[String]) -> bool {
    required
        .iter()
        .filter(|req| !req.eq_ignore_ascii_case("text"))
        .all(|req| caps.iter().any(|cap| cap.eq_ignore_ascii_case(req)))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_provider_with_routing_store_and_health(
    ctx: &ServeContext,
    attempt_config: &Map<String, Value>,
    model: &str,
    fallback_model: Option<&str>,
    conversation_id: &str,
    attempt_id: &str,
    routing_store: Option<Arc<CachedModelRoutingStore<Arc<StorageV2Client>>>>,
    preloaded_supply_health: Option<tofu_resource_fabric::supply::SupplyHealthLedger>,
) -> Result<(ResidentStreamingProvider, ResidentRouteContext), String> {
    let explicit_base_url = attempt_config
        .get("providerBaseUrl")
        .or_else(|| attempt_config.get("baseUrl"))
        .or_else(|| attempt_config.get("base_url"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| ctx.provider_base_url.clone());

    let default_max_tokens = attempt_config
        .get("maxTokens")
        .or_else(|| attempt_config.get("max_tokens"))
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .unwrap_or_else(|| super::super::agent_runner::default_turn_max_tokens(attempt_config));
    let temperature = attempt_config.get("temperature").and_then(Value::as_f64);
    let tools = attempt_config
        .get("tools")
        .and_then(Value::as_array)
        .cloned();
    let mut reasoning = super::super::tools::surface::resolve_reasoning_config(attempt_config);

    let fallback_disabled = attempt_config
        .get("disableModelFallback")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut routes: HashMap<String, Vec<WireEndpointTarget>> = HashMap::new();
    let mut context = ResidentRouteContext {
        reasoning_active: reasoning_request_is_active(reasoning.as_ref()),
        ..ResidentRouteContext::default()
    };
    let mut lazy_fallback_routes: Option<
        Arc<dyn super::super::provider_wire::LazyFallbackRouteResolver>,
    > = None;
    let known_window = |routes: &[super::super::provider_routing::ResolvedProviderRoute]| {
        routes.iter().try_fold(u64::MAX, |smallest, route| {
            route
                .context_window
                .filter(|window| *window > 0)
                .map(|window| smallest.min(window))
        })
    };

    if let Some(base_url) = explicit_base_url {
        // Explicit test override (`--provider-base-url` or attempt config override).
        let protocol_name = attempt_config
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or("openai");
        let protocol = super::super::provider_routing::ProviderDialect::parse(protocol_name)
            .map(|d| d.to_protocol())
            .or_else(|| Protocol::parse(protocol_name))
            .ok_or_else(|| format!("unsupported provider protocol {protocol_name:?}"))?;
        let api_key = attempt_config
            .get("apiKey")
            .or_else(|| attempt_config.get("api_key"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let vendor = attempt_config
            .get("vendor")
            .or_else(|| attempt_config.get("providerVendor"))
            .and_then(Value::as_str)
            .map(|v| ProviderVendor::detect(v, protocol_name, &base_url))
            .unwrap_or_else(|| ProviderVendor::detect("", protocol_name, &base_url));
        let default_headers: Vec<(String, String)> = vendor
            .default_headers()
            .iter()
            .map(|&(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        let explicit_effort = attempt_config
            .get("reasoningEffort")
            .or_else(|| attempt_config.get("reasoning_effort"))
            .and_then(Value::as_str)
            .and_then(super::super::agent_runner::parse_reasoning_effort);
        let standalone_profile = explicit_effort.map(|eff| {
            let (reasoning_arg, profile) =
                super::super::agent_runner::build_standalone_reasoning_payload(eff);
            reasoning = Some(reasoning_arg);
            profile
        });
        let make_target = |m: &str| WireEndpointTarget {
            wire_model_id: m.to_owned(),
            base_url: base_url.clone(),
            api_key: api_key.clone(),
            protocol,
            extra_headers: default_headers.clone(),
            inference_profile: standalone_profile.clone(),
            max_tokens: default_max_tokens,
            provider_id: vendor.as_str().to_owned(),
            ..WireEndpointTarget::default()
        };
        routes.insert(model.to_owned(), vec![make_target(model)]);
        if !fallback_disabled {
            if let Some(fb) = fallback_model.filter(|s| !s.is_empty() && *s != model) {
                routes.insert(fb.to_owned(), vec![make_target(fb)]);
                context.fallback_models.push(fb.to_owned());
            }
        }
    } else {
        // Production storage-backed resolution from owner's `tofu.model-routing/v2`,
        // supporting per-owner Fernet API keys, auto-refreshed OAuth tokens,
        // vendor adaptations, and retaining ALL ranked authorized endpoints for
        // circuit-breaker & transient 429/5xx failover.
        let config_dir = if ctx.data_root.join("config").is_dir() {
            ctx.data_root.join("config")
        } else {
            ctx.data_root.clone()
        };
        let cached_store = routing_store
            .unwrap_or_else(|| Arc::new(CachedModelRoutingStore::new(Arc::clone(&ctx.client))));
        let resolver = StorageProviderResolver::new(
            Arc::clone(&cached_store),
            SecretKeySource::ConfigDir(config_dir.clone()),
        )
        .with_oauth_manager(Arc::clone(&ctx.oauth_manager));
        let primary_lookup = build_lookup_from_config(ctx.owner_user_id, attempt_config, model);
        let mut effective_model = model.to_owned();
        let mut resolved_list = match resolver.resolve_all(&primary_lookup) {
            Ok(list) => list,
            Err(primary_err) => {
                // Record route-resolution failure in the unified SupplyHealthAuthority
                // and attempt seamless startup failover to the owner's healthiest
                // authorized fallback model instead of aborting before Round 1!
                let now_ms = ctx.circuit_breaker.now_ms();
                let primary_err_str = primary_err.to_string();
                let fail_route = tofu_model_routing::resilience::RouteIdentity {
                    provider_id: primary_lookup
                        .preferred_provider_id
                        .clone()
                        .unwrap_or_default(),
                    logical_model_id: model.to_owned(),
                    wire_model_id: model.to_owned(),
                    ..Default::default()
                };
                let verdict = tofu_model_routing::resilience::classify_supply_signal(
                    &tofu_model_routing::resilience::RawFailureSignal {
                        source: tofu_model_routing::resilience::ObservationSource::RouteResolution,
                        http_status: None,
                        headers: &[],
                        error_code: Some("route_resolution_failed"),
                        body_or_detail: &primary_err_str,
                        route: &fail_route,
                        now_ms,
                        oauth_refresh_exhausted: false,
                    },
                );
                ctx.circuit_breaker.authority().record_verdict(
                    &primary_lookup.tenant_id,
                    ctx.owner_user_id,
                    &verdict,
                    tofu_model_routing::resilience::ObservationSource::RouteResolution,
                    now_ms,
                );
                let mut rescued: Option<(
                    String,
                    Vec<super::super::provider_routing::ResolvedProviderRoute>,
                    String,
                )> = None;
                if !fallback_disabled {
                    let auth_doc = cached_store
                        .cached_authority(ctx.owner_user_id, &primary_lookup.tenant_id)
                        .map(|row| row.get("document").cloned().unwrap_or(row))
                        .or_else(|| {
                            let q = json!({
                                "owner_user_id": ctx.owner_user_id,
                                "tenant_id": primary_lookup.tenant_id,
                            });
                            ctx.client
                                .query("model_routing.get", q.as_object(), None, None)
                                .ok()
                                .and_then(|row| row.get("document").cloned())
                        });
                    if let Some(doc) = auth_doc {
                        context.model_routing_authority = Some(doc.clone());
                        let startup_compiled =
                            tofu_model_routing::selection::CompiledAuthority::from_normalized(
                                doc.clone(),
                            )
                            .ok();
                        let startup_ceiling = startup_compiled.as_ref().and_then(|auth| {
                            UnsolicitedFailoverCeiling::resolve(
                                attempt_config,
                                auth,
                                model,
                                primary_lookup.creator_id.as_deref(),
                            )
                        });
                        let startup_prefer_cheap = fallback_prefers_cheap_fast(attempt_config)
                            || startup_ceiling
                                .as_ref()
                                .is_some_and(|c| c.require_cheap_or_free);
                        let mut fallbacks =
                            super::super::supply_broker::resolve_healthy_fallback_models(
                                &resolver,
                                &doc,
                                ctx.owner_user_id,
                                &primary_lookup.tenant_id,
                                model,
                                "",
                                fallback_model,
                                startup_prefer_cheap,
                                required_turn_media_capabilities(attempt_config),
                                default_max_tokens,
                                &ctx.circuit_breaker,
                            );
                        if let (Some(ceiling), Some(auth)) =
                            (startup_ceiling.as_ref(), startup_compiled.as_ref())
                        {
                            fallbacks.retain(|fb| {
                                if fallback_model.is_some_and(|explicit| explicit == fb.model_id) {
                                    return true;
                                }
                                let cand_model_entry = auth
                                    .models
                                    .iter()
                                    .find(|(mref, _)| mref.model_id == fb.model_id);
                                let cand_model_obj =
                                    cand_model_entry.and_then(|(_, v)| v.as_object());
                                let cand_offering = cand_model_entry
                                    .and_then(|(mref, _)| auth.offerings_by_model.get(mref))
                                    .and_then(|offs| {
                                        offs.iter().find(|o| {
                                            o.get("enabled").and_then(Value::as_bool) != Some(false)
                                        })
                                    })
                                    .and_then(Value::as_object);
                                let cand_caps: Vec<String> = cand_model_obj
                                    .and_then(|m| m.get("capabilities"))
                                    .and_then(Value::as_array)
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(Value::as_str)
                                            .map(str::to_owned)
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                let proto =
                                    fb.targets.first().map(|t| t.protocol.name()).unwrap_or("");
                                ceiling.admits_candidate(
                                    &fb.model_id,
                                    &fb.primary_provider_id,
                                    proto,
                                    cand_offering,
                                    cand_model_obj,
                                    &cand_caps,
                                )
                            });
                        }
                        if context.reasoning_active {
                            fallbacks
                                .sort_by_key(|f| usize::from(f.reasoning_supported != Some(true)));
                        }
                        for candidate in fallbacks {
                            let rescue_lookup = RouteLookup {
                                tenant_id: primary_lookup.tenant_id.clone(),
                                ..RouteLookup::for_model(ctx.owner_user_id, &candidate.model_id)
                            };
                            if let Ok(list) = resolver.resolve_all(&rescue_lookup) {
                                if !list.is_empty() {
                                    rescued = Some((
                                        candidate.model_id,
                                        list,
                                        candidate.primary_provider_id,
                                    ));
                                    break;
                                }
                            }
                        }
                    }
                }
                match rescued {
                    Some((rescue_model, list, rescue_provider)) => {
                        context.startup_failover = Some(StartupFailover {
                            from_model: model.to_owned(),
                            to_model: rescue_model.clone(),
                            to_provider: rescue_provider,
                            reason: format!("route_resolution: {primary_err}")
                                .chars()
                                .take(300)
                                .collect(),
                        });
                        effective_model = rescue_model;
                        list
                    }
                    None => {
                        return Err(format!(
                            "storage provider route failed for {model:?}: {primary_err}"
                        ));
                    }
                }
            }
        };
        if context.model_routing_authority.is_none() {
            context.model_routing_authority =
                cached_store.cached_authority(ctx.owner_user_id, &primary_lookup.tenant_id);
        }
        // When a caller (such as the Web chat picker) pins `offeringId` for the
        // user's preferred source of a confirmed canonical model, keep that
        // selected offering first at index 0 and append all remaining
        // authorized sibling sources of the SAME canonical model behind it so
        // 429/quota exhaustion can fail over immediately in 0 ms across sources
        // (even when `disableModelFallback: true`).
        if primary_lookup.offering_id.is_some() && primary_lookup.deployment_id.is_none() {
            let pinned_is_pending = primary_lookup.offering_id.as_deref().is_some_and(|oid| {
                context
                    .model_routing_authority
                    .as_ref()
                    .map(|row| row.get("document").unwrap_or(row))
                    .and_then(|doc| doc.get("offerings"))
                    .and_then(Value::as_array)
                    .is_some_and(|offs| {
                        offs.iter().any(|o| {
                            o.get("offering_id").and_then(Value::as_str) == Some(oid)
                                && o.get("identity_state").and_then(Value::as_str)
                                    == Some("pending_identity")
                        })
                    })
            });
            if !pinned_is_pending {
                let canonical_model = resolved_list
                    .first()
                    .map(|r| r.logical_model_id.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(model)
                    .to_owned();
                let canonical_creator = resolved_list
                    .first()
                    .map(|r| r.creator_id.clone())
                    .filter(|s| !s.is_empty())
                    .or_else(|| primary_lookup.creator_id.clone().filter(|s| !s.is_empty()));
                let sibling_lookup = RouteLookup {
                    offering_id: None,
                    deployment_id: None,
                    model_id: canonical_model,
                    creator_id: canonical_creator,
                    ..primary_lookup.clone()
                };
                if let Ok(siblings) = resolver.resolve_all(&sibling_lookup) {
                    let mut seen_keys: HashSet<String> = resolved_list
                        .iter()
                        .map(|r| {
                            format!(
                                "{}|{}|{}|{}|{}",
                                r.dialect.to_protocol().name(),
                                r.base_url.trim_end_matches('/'),
                                r.wire_model_id,
                                r.credential_id,
                                r.account_id
                            )
                        })
                        .collect();
                    for sibling in siblings {
                        let key = format!(
                            "{}|{}|{}|{}|{}",
                            sibling.dialect.to_protocol().name(),
                            sibling.base_url.trim_end_matches('/'),
                            sibling.wire_model_id,
                            sibling.credential_id,
                            sibling.account_id
                        );
                        if seen_keys.insert(key) {
                            resolved_list.push(sibling);
                        }
                    }
                }
            }
        }
        context.window = known_window(&resolved_list);
        if let Some(win) = context.window {
            context
                .model_context_windows
                .insert(effective_model.clone(), win);
        }
        let config_max = attempt_config
            .get("maxTokens")
            .or_else(|| attempt_config.get("max_tokens"))
            .and_then(Value::as_u64)
            .filter(|&n| n > 0);
        if let [route] = resolved_list.as_slice() {
            if fallback_model.is_none_or(|fallback| fallback.is_empty() || fallback == model) {
                let output = config_max
                    .or(route.max_output_tokens)
                    .unwrap_or(default_max_tokens);
                context.scheduled_quote =
                    route.local_zero_price_context(output).and_then(|window| {
                        let mut budget = ContextBudgetConfig::new(conversation_id, window, output);
                        budget.tool_schema_tokens = estimate_tool_schemas_tokens(tools.as_deref());
                        let ceiling =
                            super::super::compaction::AdmissionBudget::resolve(window, output)
                                .hard_ceiling;
                        (budget.tool_schema_tokens < ceiling).then(|| scheduled_compaction::Quote {
                            budget,
                            revision: route.revision,
                            tenant: primary_lookup.tenant_id.clone(),
                        })
                    });
            }
        }
        let primary_targets: Vec<WireEndpointTarget> = resolved_list
            .into_iter()
            .map(|resolved| {
                let mut target = WireEndpointTarget::from_resolved(resolved, default_max_tokens);
                if let Some(max_t) = config_max {
                    target.max_tokens = max_t;
                }
                target
            })
            .collect();
        let primary_provider_id = primary_targets
            .first()
            .map(|t| t.provider_id.clone())
            .unwrap_or_default();
        routes.insert(effective_model.clone(), primary_targets);
        // Hydrate durable SupplyHealthLedger quota resets AND live in-memory
        // credential cooldowns into the circuit breaker and `routing_health`,
        // keeping sibling OAuth accounts sharing one `credential_id` isolated.
        let supply_ledger = if let Some(preloaded) = preloaded_supply_health {
            preloaded
        } else if ctx.owner_user_id > 0 {
            super::super::tools::resource_brief::load_supply_health(&ctx.client, ctx.owner_user_id)
        } else {
            tofu_resource_fabric::supply::SupplyHealthLedger::default()
        };
        let now_ms = ctx.circuit_breaker.now_ms();
        let now_s = (now_ms as f64) / 1000.0;
        let mut routing_health = ctx.circuit_breaker.authority().to_routing_health_table(
            &primary_lookup.tenant_id,
            ctx.owner_user_id,
            0,
            now_ms,
        );
        if !primary_lookup.tenant_id.trim().is_empty() {
            ctx.circuit_breaker.authority().merge_into_health_table(
                &mut routing_health,
                "",
                ctx.owner_user_id,
                0,
                now_ms,
            );
        }
        for (supply_id, rec) in &supply_ledger.entries {
            if rec.status == tofu_resource_fabric::supply::SupplyHealthStatus::Exhausted {
                if let Some(until_ms) = rec.cooled_until_ms.and_then(|ms| u64::try_from(ms).ok()) {
                    if until_ms > now_ms && supply_id.starts_with("cred:") {
                        let detail = rec.detail.as_deref().unwrap_or("");
                        if tofu_model_routing::health::is_misclassified_transient_rate_limit_detail(
                            detail,
                        ) {
                            continue;
                        }
                        ctx.circuit_breaker.hydrate_quota_exhausted_for_owner(
                            ctx.owner_user_id,
                            supply_id,
                            until_ms,
                            detail,
                        );
                        record_credential_supply_unavailable(
                            &mut routing_health,
                            supply_id,
                            until_ms,
                            now_s,
                            detail,
                        );
                    }
                }
            }
        }
        for (supply_id, until_ms, _is_quota, detail) in ctx
            .circuit_breaker
            .active_credential_cooldowns_for_owner(ctx.owner_user_id)
        {
            record_credential_supply_unavailable(
                &mut routing_health,
                &supply_id,
                until_ms,
                now_s,
                &detail,
            );
        }
        // Also reflect any in-memory exhausted targets for `model` into `routing_health`.
        if let Some(primary_list) = routes.get(model) {
            for target in primary_list {
                if let Some((reset_ms, detail)) = ctx
                    .circuit_breaker
                    .target_quota_exhausted_until_for_owner(ctx.owner_user_id, target)
                {
                    let supply_id = target.credential_scope_key();
                    if !supply_id.is_empty() {
                        record_credential_supply_unavailable(
                            &mut routing_health,
                            &supply_id,
                            reset_ms,
                            now_s,
                            detail.as_deref().unwrap_or("insufficient_quota"),
                        );
                    }
                }
            }
        }
        if !fallback_disabled {
            let compiled_auth_opt = context.model_routing_authority.as_ref().and_then(|row| {
                cached_compiled_authority(
                    &ctx.data_root,
                    ctx.owner_user_id,
                    &primary_lookup.tenant_id,
                    row,
                )
            });
            let plan_subscription_ids =
                tofu_model_routing::subscriptions::known_plan_subscription_ids();
            let mut model_order: Vec<String> = Vec::new();
            let mut grouped_specs: HashMap<String, LazyFallbackModelSpec> = HashMap::new();
            let mut grouped_caps: HashMap<String, Vec<String>> = HashMap::new();
            let mut grouped_providers: HashMap<String, Vec<String>> = HashMap::new();
            let mut grouped_windows: HashMap<String, u64> = HashMap::new();
            let mut grouped_reasoning: HashMap<String, bool> = HashMap::new();
            let required_capabilities = required_turn_media_capabilities(attempt_config);
            // Interactive chat, Coordinators, and explicit `deep_reasoning`
            // Workers preserve unrestricted failover (`None`). Delegated
            // non-`deep_reasoning` Workers, `local_private`, and Watchdog
            // enforce an objective market-price failover ceiling on BOTH
            // inherited `fallbackModel` and catalog failover candidates so
            // global `server_config.json` defaults or cheap-pool 429s never
            // silently escalate background fan-out onto flagship subscriptions.
            let failover_ceiling = compiled_auth_opt.as_ref().and_then(|compiled_auth| {
                UnsolicitedFailoverCeiling::resolve(
                    attempt_config,
                    compiled_auth,
                    &effective_model,
                    primary_lookup.creator_id.as_deref(),
                )
            });

            // Resolve and filter explicit `fallback_model` lazily from the
            // revision-cached `CompiledAuthority` after hydrating
            // `SupplyHealthLedger` into `ctx.circuit_breaker`, avoiding
            // `model_routing.secret.get` / Fernet / OAuth refresh on Turn
            // startup while preserving exact `context.window` & circuit-breaker
            // admission semantics.
            if let Some(fb) = fallback_model.filter(|s| !s.is_empty() && *s != model) {
                if let Some(ref compiled_auth) = compiled_auth_opt {
                    if let Ok(fb_sel) = compiled_auth.resolve_compatible_model(fb, "", "") {
                        let fb_opts = tofu_model_routing::traversal::CompileOptions {
                            now: now_s,
                            ..Default::default()
                        };
                        if let Ok(trav) = tofu_model_routing::traversal::traverse_candidates(
                            compiled_auth,
                            &fb_sel,
                            &fb_opts,
                            Some(&mut routing_health),
                        ) {
                            let mut fb_probes: Vec<WireEndpointTarget> = Vec::new();
                            let mut fb_providers: Vec<String> = Vec::new();
                            let mut fb_window: Option<u64> = None;
                            let mut fb_all_have_window = true;
                            let mut fb_creator: Option<String> = None;
                            let mut fb_caps: Vec<String> = Vec::new();
                            for cand in trav.candidates {
                                let proto = cand
                                    .connection
                                    .get("protocol")
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                let Some(dialect) =
                                    super::super::provider_routing::ProviderDialect::parse(proto)
                                else {
                                    continue;
                                };
                                let (provider_id, probe) = build_zero_secret_probe_target(
                                    &cand,
                                    fb,
                                    dialect,
                                    &plan_subscription_ids,
                                );
                                if let Some(ref ceiling) = failover_ceiling {
                                    let cand_caps: Vec<String> = cand
                                        .model
                                        .as_ref()
                                        .and_then(|m| m.get("capabilities"))
                                        .and_then(Value::as_array)
                                        .filter(|arr| !arr.is_empty())
                                        .or_else(|| {
                                            cand.offering
                                                .get("capabilities")
                                                .and_then(Value::as_array)
                                        })
                                        .map(|arr| {
                                            arr.iter()
                                                .filter_map(Value::as_str)
                                                .map(str::to_owned)
                                                .collect()
                                        })
                                        .unwrap_or_default();
                                    if !ceiling.admits_candidate(
                                        fb,
                                        &provider_id,
                                        proto,
                                        cand.offering.as_object(),
                                        cand.model.as_ref().and_then(Value::as_object),
                                        &cand_caps,
                                    ) {
                                        continue;
                                    }
                                }
                                if ctx
                                    .circuit_breaker
                                    .state_for_target_for_owner(ctx.owner_user_id, &probe)
                                    == super::super::provider_wire::CircuitState::Open
                                {
                                    continue;
                                }
                                let cand_win = cand
                                    .offering
                                    .get("context_window")
                                    .and_then(Value::as_u64)
                                    .filter(|&w| w > 0)
                                    .or_else(|| {
                                        cand.model
                                            .as_ref()
                                            .and_then(|m| m.get("context_window"))
                                            .and_then(Value::as_u64)
                                            .filter(|&w| w > 0)
                                    });
                                match cand_win {
                                    Some(w) => {
                                        fb_window = Some(fb_window.map_or(w, |prev| prev.min(w)));
                                    }
                                    None => fb_all_have_window = false,
                                }
                                if fb_creator.is_none() {
                                    fb_creator = cand
                                        .model
                                        .as_ref()
                                        .and_then(|m| m.get("creator_id"))
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                        .map(str::to_owned);
                                }
                                if fb_caps.is_empty() {
                                    if let Some(arr) = cand
                                        .model
                                        .as_ref()
                                        .and_then(|m| m.get("capabilities"))
                                        .and_then(Value::as_array)
                                        .filter(|arr| !arr.is_empty())
                                        .or_else(|| {
                                            cand.offering
                                                .get("capabilities")
                                                .and_then(Value::as_array)
                                        })
                                    {
                                        fb_caps = arr
                                            .iter()
                                            .filter_map(Value::as_str)
                                            .map(str::to_owned)
                                            .collect();
                                    }
                                }
                                if let Some(rs) = candidate_reasoning_supported(
                                    cand.model.as_ref(),
                                    &cand.offering,
                                ) {
                                    grouped_reasoning
                                        .entry(fb.to_owned())
                                        .and_modify(|existing| *existing |= rs)
                                        .or_insert(rs);
                                }
                                fb_probes.push(probe);
                                if !provider_id.is_empty()
                                    && !fb_providers.iter().any(|p| p == &provider_id)
                                {
                                    fb_providers.push(provider_id);
                                }
                            }
                            if !fb_probes.is_empty()
                                && capabilities_satisfy_required(&fb_caps, &required_capabilities)
                            {
                                // Record the fallback's exact context window in
                                // `model_context_windows` without shrinking the
                                // primary model's `context.window`: `session.rs`
                                // dynamically reconfigures budget & ledger
                                // `b_hist_tokens` whenever failover actually
                                // switches models.
                                if let Some(w) = fb_all_have_window.then_some(fb_window).flatten() {
                                    grouped_windows.insert(fb.to_owned(), w);
                                }
                                model_order.push(fb.to_owned());
                                grouped_specs.insert(
                                    fb.to_owned(),
                                    LazyFallbackModelSpec {
                                        creator_id: fb_creator,
                                        probe_targets: fb_probes,
                                    },
                                );
                                if !fb_caps.is_empty() {
                                    grouped_caps.insert(fb.to_owned(), fb_caps);
                                }
                                if !fb_providers.is_empty() {
                                    grouped_providers.insert(fb.to_owned(), fb_providers);
                                }
                            }
                        }
                    }
                } else {
                    let fb_lookup = RouteLookup::for_model(ctx.owner_user_id, fb);
                    if let Ok(fb_list) = resolver.resolve_all(&fb_lookup) {
                        let admissible: Vec<(WireEndpointTarget, Option<u64>)> = fb_list
                            .into_iter()
                            .filter_map(|fb_resolved| {
                                let window = fb_resolved.context_window.filter(|w| *w > 0);
                                let target = WireEndpointTarget::from_resolved(
                                    fb_resolved,
                                    default_max_tokens,
                                );
                                (ctx.circuit_breaker
                                    .state_for_target_for_owner(ctx.owner_user_id, &target)
                                    != super::super::provider_wire::CircuitState::Open)
                                    .then_some((target, window))
                            })
                            .collect();
                        if !admissible.is_empty() {
                            let fb_window = admissible
                                .iter()
                                .try_fold(u64::MAX, |smallest, (_, window)| {
                                    window.map(|w| smallest.min(w))
                                });
                            if let Some(fb_win) = fb_window {
                                context.model_context_windows.insert(fb.to_owned(), fb_win);
                            }
                            let mut fb_targets: Vec<WireEndpointTarget> =
                                admissible.into_iter().map(|(target, _)| target).collect();
                            if !primary_provider_id.is_empty() {
                                fb_targets.sort_by_key(|t| {
                                    usize::from(t.provider_id == primary_provider_id)
                                });
                            }
                            routes.insert(fb.to_owned(), fb_targets);
                            context.fallback_models.push(fb.to_owned());
                        }
                    }
                }
            }
            if let Some(ref compiled_auth) = compiled_auth_opt {
                {
                    let primary_ref = compiled_auth
                        .models
                        .keys()
                        .find(|mref| {
                            mref.model_id == effective_model
                                && primary_lookup
                                    .creator_id
                                    .as_deref()
                                    .is_none_or(|c| c == mref.creator_id)
                        })
                        .cloned();
                    let prefer_cheap_fast = fallback_prefers_cheap_fast(attempt_config)
                        || failover_ceiling
                            .as_ref()
                            .is_some_and(|c| c.require_cheap_or_free);
                    let failed_sel = tofu_model_routing::domain::NativeModelSelection {
                        model: primary_ref.clone(),
                        provider_offering: None,
                        preferred_provider_id: primary_provider_id.clone(),
                    };
                    let opts = tofu_model_routing::traversal::CompileOptions {
                        required_capabilities: required_capabilities.clone(),
                        now: now_s,
                        ..Default::default()
                    };
                    let aa_snapshot = tofu_model_routing::capability_rank::load_cached_aa_snapshot(
                        &ctx.data_root,
                        now_s,
                    );
                    if let Ok(ranked) =
                        tofu_model_routing::traversal::compile_cost_optimal_fallbacks_with_intelligence(
                            compiled_auth,
                            &failed_sel,
                            &opts,
                            Some(&mut routing_health),
                            &[],
                            prefer_cheap_fast,
                            aa_snapshot.as_deref(),
                        )
                    {
                        const CHAT_EXCLUDED_CAPS: &[&str] = &[
                            "audio_gen",
                            "embedding",
                            "image_gen",
                            "reranking",
                            "transcription",
                            "tts",
                            "video_gen",
                        ];
                        let excluded_models: std::collections::HashSet<String> = [
                            model.to_owned(),
                            effective_model.clone(),
                        ]
                        .into_iter()
                        .chain(context.fallback_models.iter().cloned())
                        .chain(model_order.iter().cloned())
                        .collect();
                        // Defer secret RPCs/Fernet/OAuth for catalog fallbacks until selected.
                        for cand in ranked {
                            let proto = cand
                                .connection
                                .get("protocol")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let Some(dialect) =
                                super::super::provider_routing::ProviderDialect::parse(proto)
                            else {
                                continue;
                            };
                            let model_kind = cand
                                .offering
                                .get("model_kind")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if !model_kind.is_empty() && model_kind != "chat" {
                                continue;
                            }
                            let Some(cand_model_obj) = cand.model.as_ref() else {
                                continue;
                            };
                            let Some(cand_model_id) = cand_model_obj
                                .get("model_id")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            else {
                                continue;
                            };
                            if excluded_models.contains(cand_model_id) {
                                continue;
                            }
                            let cand_caps: Vec<String> = cand_model_obj
                                .get("capabilities")
                                .and_then(Value::as_array)
                                .filter(|arr| !arr.is_empty())
                                .or_else(|| {
                                    cand.offering.get("capabilities").and_then(Value::as_array)
                                })
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(Value::as_str)
                                        .map(str::to_owned)
                                        .collect()
                                })
                                .unwrap_or_default();
                            if cand_caps
                                .iter()
                                .any(|c| CHAT_EXCLUDED_CAPS.contains(&c.as_str()))
                            {
                                continue;
                            }
                            let (provider_id, probe) = build_zero_secret_probe_target(
                                &cand,
                                cand_model_id,
                                dialect,
                                &plan_subscription_ids,
                            );
                            if let Some(ref ceiling) = failover_ceiling {
                                if !ceiling.admits_candidate(
                                    cand_model_id,
                                    &provider_id,
                                    proto,
                                    cand.offering.as_object(),
                                    cand_model_obj.as_object(),
                                    &cand_caps,
                                ) {
                                    continue;
                                }
                            }
                            if ctx
                                .circuit_breaker
                                .state_for_target_for_owner(ctx.owner_user_id, &probe)
                                == super::super::provider_wire::CircuitState::Open
                            {
                                continue;
                            }
                            let creator_id = cand_model_obj
                                .get("creator_id")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned);
                            if !grouped_specs.contains_key(cand_model_id) {
                                model_order.push(cand_model_id.to_owned());
                                grouped_specs.insert(
                                    cand_model_id.to_owned(),
                                    LazyFallbackModelSpec {
                                        creator_id,
                                        probe_targets: Vec::new(),
                                    },
                                );
                                if !cand_caps.is_empty() {
                                    grouped_caps.insert(cand_model_id.to_owned(), cand_caps);
                                }
                            }
                            if let Some(spec) = grouped_specs.get_mut(cand_model_id) {
                                spec.probe_targets.push(probe);
                            }
                            if let Some(rs) =
                                candidate_reasoning_supported(Some(cand_model_obj), &cand.offering)
                            {
                                grouped_reasoning
                                    .entry(cand_model_id.to_owned())
                                    .and_modify(|existing| *existing |= rs)
                                    .or_insert(rs);
                            }
                            if let Some(cand_win) = cand
                                .offering
                                .get("context_window")
                                .and_then(Value::as_u64)
                                .filter(|&w| w > 0)
                                .or_else(|| {
                                    cand_model_obj
                                        .get("context_window")
                                        .and_then(Value::as_u64)
                                        .filter(|&w| w > 0)
                                })
                            {
                                grouped_windows
                                    .entry(cand_model_id.to_owned())
                                    .and_modify(|existing| *existing = (*existing).min(cand_win))
                                    .or_insert(cand_win);
                            }
                            if !provider_id.is_empty() {
                                let plist = grouped_providers
                                    .entry(cand_model_id.to_owned())
                                    .or_default();
                                if !plist.iter().any(|existing| existing == &provider_id) {
                                    plist.push(provider_id);
                                }
                            }
                        }
                    }
                    for cand_model_id in model_order {
                        if let Some(w) = grouped_windows.remove(&cand_model_id) {
                            context
                                .model_context_windows
                                .insert(cand_model_id.clone(), w);
                        }
                        if let Some(caps) = grouped_caps.remove(&cand_model_id) {
                            context
                                .model_capabilities
                                .insert(cand_model_id.clone(), caps);
                        }
                        if let Some(rs) = grouped_reasoning.remove(&cand_model_id) {
                            context
                                .model_reasoning_supported
                                .insert(cand_model_id.clone(), rs);
                        }
                        if let Some(mut plist) = grouped_providers.remove(&cand_model_id) {
                            if !primary_provider_id.is_empty() {
                                plist.sort_by_key(|pid| usize::from(pid == &primary_provider_id));
                            }
                            context.model_providers.insert(cand_model_id.clone(), plist);
                        }
                        context.fallback_models.push(cand_model_id);
                    }
                    if !grouped_specs.is_empty() {
                        lazy_fallback_routes = Some(Arc::new(StorageLazyFallbackResolver {
                            routing_store: Arc::clone(&cached_store),
                            config_dir: config_dir.clone(),
                            oauth_manager: Arc::clone(&ctx.oauth_manager),
                            circuit_breaker: Arc::clone(&ctx.circuit_breaker),
                            owner_user_id: ctx.owner_user_id,
                            tenant_id: primary_lookup.tenant_id.clone(),
                            primary_provider_id: primary_provider_id.clone(),
                            default_max_tokens,
                            config_max,
                            specs: grouped_specs,
                            resolved_cache: Mutex::new(HashMap::new()),
                        }));
                    }
                    // Record capabilities and reasoning support for explicit
                    // `fallback_model` and primary when not already captured above.
                    for mname in std::iter::once(model.to_owned())
                        .chain(context.fallback_models.iter().cloned())
                    {
                        if let Some((_, m)) = compiled_auth
                            .models
                            .iter()
                            .find(|(mref, _)| mref.model_id == mname)
                        {
                            if !context.model_capabilities.contains_key(&mname) {
                                if let Some(caps) = m.get("capabilities").and_then(Value::as_array)
                                {
                                    let list: Vec<String> = caps
                                        .iter()
                                        .filter_map(Value::as_str)
                                        .map(str::to_owned)
                                        .collect();
                                    if !list.is_empty() {
                                        context.model_capabilities.insert(mname.clone(), list);
                                    }
                                }
                            }
                            if let std::collections::hash_map::Entry::Vacant(e) =
                                context.model_reasoning_supported.entry(mname)
                            {
                                if let Some(rs) =
                                    candidate_reasoning_supported(Some(m), &Value::Null)
                                {
                                    e.insert(rs);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let mut wire_extras = serde_json::Map::new();
    for key in [
        "_executable_tool_catalog",
        "_tool_wire_catalog",
        "_tool_search_mode",
        "_tool_search_fail_open",
        "_tool_search_catalog_size",
        "_tool_searchable_count",
        "_tool_schema_budget_tokens",
        "_tool_discovery_policy_by_name",
        "_frontend_selected_tool_names",
        "_required_direct_tool_names",
        "_programmatic_tool_calling",
        "_programmatic_stage",
        "_programmatic_tier",
        "_programmatic_eligible_tools",
        "_programmatic_exposure",
        "_force_local_programmatic",
        "_wire_tool_rows",
        "tool_choice",
    ] {
        if let Some(val) = attempt_config.get(key) {
            if !val.is_null() {
                wire_extras.insert(key.to_owned(), val.clone());
            }
        }
    }
    if attempt_config
        .get("cacheExtendedTtl")
        .or_else(|| attempt_config.get("extended_cache_ttl"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        wire_extras.insert("_extended_cache_ttl".to_owned(), Value::Bool(true));
    }
    for (mname, targets) in &routes {
        let mut providers = Vec::new();
        for target in targets {
            let pid = target.provider_id.trim();
            if !pid.is_empty() && !providers.iter().any(|existing: &String| existing == pid) {
                providers.push(pid.to_owned());
            }
            if !context.model_reasoning_supported.contains_key(mname) {
                match target
                    .inference_profile
                    .as_ref()
                    .and_then(|p| p.get("reasoning"))
                    .and_then(|r| r.get("support"))
                    .and_then(Value::as_str)
                {
                    Some("supported") => {
                        context
                            .model_reasoning_supported
                            .insert(mname.clone(), true);
                    }
                    Some("unsupported") => {
                        context
                            .model_reasoning_supported
                            .insert(mname.clone(), false);
                    }
                    _ => {}
                }
            }
        }
        if !providers.is_empty() {
            context.model_providers.insert(mname.clone(), providers);
        }
    }
    context.reasoning_active = reasoning_request_is_active(reasoning.as_ref());

    let wire_extras = (!wire_extras.is_empty()).then_some(wire_extras);

    Ok((
        ResilientStreamingProvider {
            routes,
            transport: Arc::clone(&ctx.transport),
            retry: RetryBackoffConfig::default(),
            temperature,
            tools,
            reasoning,
            lineage: conversation_id.to_owned(),
            working_dir: ctx.data_root.to_string_lossy().into_owned(),
            trace_id: format!("resident-{attempt_id}"),
            sleep_fn: None,
            circuit_breaker: Some(Arc::clone(&ctx.circuit_breaker)),
            wire_extras,
            oauth_manager: Some(Arc::clone(&ctx.oauth_manager)),
            owner_user_id: ctx.owner_user_id,
            lazy_fallback_routes,
        },
        context,
    ))
}

fn record_credential_supply_unavailable(
    health: &mut tofu_model_routing::health::HealthTable,
    supply_id: &str,
    until_ms: u64,
    now_s: f64,
    detail: &str,
) {
    let Some((provider, cred_id, acct_id)) =
        tofu_resource_fabric::supply::SupplyHealthLedger::parse_credential_supply_id(supply_id)
    else {
        return;
    };
    let is_multi_account_oauth = provider.starts_with("oauth_") && !acct_id.is_empty();
    let reason = if detail.is_empty() {
        "insufficient_quota"
    } else {
        detail
    };
    if !cred_id.is_empty() && !is_multi_account_oauth {
        health.record_unavailable_until(
            tofu_model_routing::health::HealthTarget::new("credential", cred_id, ""),
            reason,
            (until_ms as f64) / 1000.0,
            now_s,
        );
    }
    if !acct_id.is_empty() && !provider.is_empty() {
        health.record_unavailable_until(
            tofu_model_routing::health::HealthTarget::new(
                "subscription_account",
                acct_id,
                provider,
            ),
            reason,
            (until_ms as f64) / 1000.0,
            now_s,
        );
    }
}

pub(super) fn finish_worker_job(
    client: &StorageV2Client,
    task_id: &str,
    claim: &WorkerClaim,
    status: &str,
    error: Value,
) -> Option<Value> {
    let cmd_id = format!("complete:{task_id}:{}", claim.fencing_token);
    match complete_worker_job(
        client,
        task_id,
        claim,
        status,
        task_id,
        error.clone(),
        now_unix_ms(),
        &cmd_id,
    ) {
        Ok(mut receipt) if receipt["ok"] == true && receipt["job"].is_object() => {
            Some(receipt["job"].take())
        }
        Ok(receipt) => {
            // Storage refuses non-"cancelled" completion when `cancel_requested_at_ms > 0`
            // (`stale_fence_or_cancelled`). If a Stop/cancel raced with a terminal Turn
            // settlement (or was already recorded before reclaim), verify we still hold
            // the live fence with cancellation requested and close the job as `"cancelled"`
            // under a distinct idempotency key instead of stranding it in an infinite
            // lease-expiry reclaim loop.
            if status != "cancelled"
                && !task_id.starts_with("orchestration-role:")
                && receipt["error"].as_str() == Some("stale_fence_or_cancelled")
                && verify_worker_claim_state(client, task_id, claim, now_unix_ms())
                    .is_ok_and(|state| state["ok"] == true && worker_cancellation_requested(&state))
            {
                let cancel_cmd_id = format!("complete:{task_id}:{}:cancelled", claim.fencing_token);
                match complete_worker_job(
                    client,
                    task_id,
                    claim,
                    "cancelled",
                    task_id,
                    error,
                    now_unix_ms(),
                    &cancel_cmd_id,
                ) {
                    Ok(mut cancel_receipt)
                        if cancel_receipt["ok"] == true && cancel_receipt["job"].is_object() =>
                    {
                        return Some(cancel_receipt["job"].take());
                    }
                    Ok(cancel_receipt) => {
                        eprintln!(
                            "tofu-engine serve: worker_job.complete({task_id}, cancelled) was not acknowledged ({})",
                            cancel_receipt["error"].as_str().unwrap_or("unknown")
                        );
                        return None;
                    }
                    Err(err) => {
                        eprintln!(
                            "tofu-engine serve: worker_job.complete({task_id}, cancelled) failed: {}: {}",
                            err.code, err.message
                        );
                        return None;
                    }
                }
            }
            eprintln!(
                "tofu-engine serve: worker_job.complete({task_id}, {status}) was not acknowledged ({})",
                receipt["error"].as_str().unwrap_or("unknown")
            );
            None
        }
        Err(err) => {
            eprintln!(
                "tofu-engine serve: worker_job.complete({task_id}) failed: {}: {}",
                err.code, err.message
            );
            None
        }
    }
}

pub(super) fn pending_interruption_error(cause: &str) -> Value {
    if matches!(
        cause,
        PROJECT_DISPATCH_RUNTIME_UNAVAILABLE | "external_runtime_admission_required"
    ) {
        json!({"code": cause})
    } else {
        json!({})
    }
}

/// A job refused before engine entry still owes the browser a
/// terminal Turn. Publish it under the worker fence before closing the job.
pub(super) fn settle_pending_interruption(
    ctx: &ServeContext,
    claim: &WorkerClaim,
    identity: &StorageIdentity,
    cause: &str,
) {
    let command_prefix = if cause == "user_abort" {
        "stop-pending"
    } else {
        "project-dispatch-fence"
    };
    let result = (|| {
        let turn = read_turn_record(
            &ctx.client,
            identity.owner_user_id,
            &identity.conversation_id,
            &identity.turn_id,
        )?;
        let (Some(base_revision), Some(projection)) = (
            turn["projectionRevision"].as_u64(),
            turn["projection"].as_object(),
        ) else {
            return Ok(false);
        };
        if turn["currentAttemptId"] != identity.attempt_id || turn["status"] != "pending" {
            return Ok(false);
        }
        let response = retire_attempt_interrupted(
            &ctx.client,
            identity,
            base_revision,
            projection.clone(),
            1,
            cause,
            now_unix_ms(),
            Some(claim),
            &format!(
                "{command_prefix}:{}:{}",
                identity.attempt_id, claim.fencing_token
            ),
        )?;
        Ok::<_, StoreError>(response["applied"] == true)
    })();
    match result {
        Ok(true) => {
            finish_worker_job(
                &ctx.client,
                &identity.task_id,
                claim,
                "cancelled",
                pending_interruption_error(cause),
            );
        }
        other => eprintln!(
            "tofu-engine serve: pending interruption of {} did not settle: {other:?}",
            identity.attempt_id
        ),
    }
}

fn retire_takeover_command_id(owner_user_id: u64, attempt_id: &str, fencing_token: u64) -> String {
    let token = fencing_token.to_string();
    let candidate = format!("retire-takeover:{attempt_id}:{token}");
    super::execute_job::bounded_receipt_command_id(
        "retire-takeover",
        owner_user_id,
        candidate,
        &[attempt_id, &token],
    )
}

/// Handle takeover of an already-entered `running` attempt whose owning process
/// died (e.g., `SIGKILL` followed by lease takeover / storage epoch rotation) or
/// whose terminal commit was transiently deferred in-process (`worker.deferred`).
/// Fails closed if the recorded source PID is still alive and actively running
/// the attempt.
pub(super) fn recover_crashed_running_attempt(
    ctx: &ServeContext,
    job: &Value,
    task_id: &str,
    claim: &WorkerClaim,
    attempt: &Value,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
) {
    let config_map = attempt
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let project_dispatch = config_map.contains_key(PROJECT_DISPATCH_ADMISSION_KEY);

    let recorded_pid = config_map
        .get(WORKER_EXECUTION_CONFIG_KEY)
        .and_then(|w| w.get("process"))
        .and_then(|p| p.get("pid"))
        .and_then(Value::as_u64)
        .and_then(|p| u32::try_from(p).ok());
    let same_pid = recorded_pid == Some(std::process::id());

    // Fail closed if the original worker execution witness names a live PID
    // (foreign process still running, OR the exact attempt is still live in
    // this process's `ActiveTurnRegistry`). Missing PID is not evidence of
    // death: a live in-process attempt must still never be retired.
    if let Some(pid) = recorded_pid {
        if !same_pid {
            if let Err(err) = verify_process_dead(pid) {
                eprintln!(
                    "tofu-engine serve: refusing takeover of live source attempt {attempt_id}: {err}"
                );
                return;
            }
        } else if ctx.registry.has_live_attempt(attempt_id) {
            eprintln!("tofu-engine serve: refusing takeover of live same-pid attempt {attempt_id}");
            return;
        }
    } else if ctx.registry.has_live_attempt(attempt_id) {
        eprintln!("tofu-engine serve: refusing takeover of live no-pid attempt {attempt_id}");
        return;
    }

    // Same-PID re-entry (e.g. `worker.deferred` after a transient storage
    // conflict on terminal commit): re-verify authoritative storage status first
    // so an attempt whose terminal commit actually landed is settled truthfully
    // instead of retired as a phantom `server_restart`.
    let was_marked_deferred = ctx.registry.take_deferred_attempt(attempt_id);
    let job_suspended = job.get("status").and_then(Value::as_str) == Some("suspended");
    let in_process_deferred = same_pid || was_marked_deferred || job_suspended;
    if in_process_deferred {
        if let Ok(fresh) = read_attempt(&ctx.client, ctx.owner_user_id, attempt_id, false) {
            let fresh_status = fresh.get("status").and_then(Value::as_str).unwrap_or("");
            if matches!(
                fresh_status,
                "completed" | "failed" | "cancelled" | "interrupted" | "truncated"
            ) {
                let job_status = match fresh_status {
                    "completed" => "succeeded",
                    "cancelled" => "cancelled",
                    _ => "failed",
                };
                let err_detail = attempt_error_detail(&fresh);
                finish_worker_job(
                    &ctx.client,
                    task_id,
                    claim,
                    job_status,
                    json!({
                        "code": "deferred_attempt_already_terminal",
                        "sourceAttemptId": attempt_id,
                        "status": fresh_status,
                    }),
                );
                if let Some(worker_scope) = config_map
                    .get(super::super::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY)
                {
                    let worker_terminal = match fresh_status {
                        "completed" => "completed",
                        "cancelled" => "cancelled",
                        _ => "failed",
                    };
                    let final_text = if fresh_status == "completed" {
                        read_turn_record(&ctx.client, ctx.owner_user_id, conversation_id, turn_id)
                            .ok()
                            .and_then(|t| {
                                t.pointer("/projection/content")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned)
                            })
                            .unwrap_or_default()
                    } else {
                        String::new()
                    };
                    super::super::tools::coordination_runtime::settle_delegated_worker_attempt(
                        &ctx.client,
                        ctx.owner_user_id,
                        conversation_id,
                        Some(attempt_id),
                        worker_scope,
                        worker_terminal,
                        &final_text,
                        err_detail.as_deref(),
                        &ctx.data_root,
                        None,
                    );
                }
                super::execute_job::drain_next_queued_turn(ctx, conversation_id, &config_map);
                return;
            }
        }
    }

    let retire_cause = if in_process_deferred {
        "deferred_terminal_recovery"
    } else {
        "server_restart"
    };
    let fallback_error_code = if in_process_deferred {
        "deferred_terminal_recovery"
    } else {
        "restarted"
    };

    let now = now_unix_ms();
    let retired = match retire_dead_source_attempt(
        &ctx.client,
        &RetireSourceRequest {
            owner_user_id: ctx.owner_user_id,
            conversation_id: conversation_id.to_owned(),
            turn_id: turn_id.to_owned(),
            source_attempt_id: attempt_id.to_owned(),
            proof: DeadProcessProof::WorkerTakeoverClaim(claim.clone()),
            cause: retire_cause.into(),
            now_ms: now,
            command_id: retire_takeover_command_id(
                ctx.owner_user_id,
                attempt_id,
                claim.fencing_token,
            ),
        },
    ) {
        Ok(snapshot) => snapshot,
        Err(err) => {
            eprintln!("tofu-engine serve: retire_dead_source_attempt({attempt_id}) failed: {err}");
            // Never permanently close the worker job while the attempt itself is
            // still live (`pending` / `running`): doing so strands the Turn as a
            // permanent zombie because `worker_job.claim_next` never reclaims a
            // terminal job. Only fail the job once the attempt is proven non-live
            // or missing; otherwise defer for clean retry after the transient fault.
            let attempt_still_live =
                read_attempt(&ctx.client, ctx.owner_user_id, attempt_id, false)
                    .map(|doc| {
                        matches!(
                            doc.get("status").and_then(Value::as_str),
                            Some("pending" | "running")
                        )
                    })
                    .unwrap_or(true);
            if attempt_still_live {
                if in_process_deferred {
                    ctx.registry.mark_deferred_attempt(attempt_id);
                }
                super::integration::defer_claimed_effect(ctx, job, claim);
            } else {
                finish_worker_job(
                    &ctx.client,
                    task_id,
                    claim,
                    "failed",
                    json!({"code": err.code.as_str(), "detail": err.detail}),
                );
            }
            return;
        }
    };

    // Closing the source job serializes with Stop. The receipt reflects any
    // cancellation committed even after the source's retirement probe.
    let retirement_code = if project_dispatch {
        PROJECT_DISPATCH_RUNTIME_UNAVAILABLE
    } else if in_process_deferred {
        "deferred_terminal_recovery_retired"
    } else {
        "server_restart_retired"
    };
    let Some(closed) = finish_worker_job(
        &ctx.client,
        task_id,
        claim,
        "cancelled",
        json!({"code": retirement_code, "sourceAttemptId": attempt_id}),
    ) else {
        return;
    };

    // Project authorization names the original physical Attempt. Only the
    // project continuation owner can admit a successor under that grant.
    // Bounded executions (`executionLimits`) are also excluded inside
    // `dispatch_or_reconcile_successor_inner`. Uncapped resumed attempts
    // survive subsequent crashes and restarts cleanly through multi-hop
    // lineage verification.
    if worker_cancellation_requested(&closed) || ctx.shutdown.load(Ordering::SeqCst) {
        if !ctx.shutdown.load(Ordering::SeqCst) {
            if let Some(worker_scope) = config_map
                .get(super::super::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY)
            {
                let term = if worker_cancellation_requested(&closed) {
                    "cancelled"
                } else {
                    "failed"
                };
                super::super::tools::coordination_runtime::settle_delegated_worker_attempt(
                    &ctx.client,
                    ctx.owner_user_id,
                    conversation_id,
                    Some(attempt_id),
                    worker_scope,
                    term,
                    "",
                    Some(retirement_code),
                    &ctx.data_root,
                    None,
                );
            }
            super::execute_job::drain_next_queued_turn(ctx, conversation_id, &config_map);
        }
        return;
    }

    match dispatch_or_reconcile_restart_successor(
        ctx,
        &retired.conversation_id,
        &retired.turn_id,
        attempt_id,
        Some(retired.projection_revision),
        &config_map,
    ) {
        RestartSuccessorOutcome::Live(successor_attempt_id) => {
            if let Some(worker_scope) = config_map
                .get(super::super::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY)
            {
                if let Err(err) = super::super::tools::coordination_runtime::record_delegated_worker_restart_handoff(
                    &ctx.client,
                    ctx.owner_user_id,
                    worker_scope,
                    attempt_id,
                    &successor_attempt_id,
                ) {
                    eprintln!(
                        "tofu-engine serve: delegated worker restart handoff persistence failed attempt={attempt_id} successor={successor_attempt_id}: {err}"
                    );
                }
            }
        }
        RestartSuccessorOutcome::AlreadyTerminal {
            attempt_id: successor_attempt_id,
            status,
            error_detail,
        } => {
            // A concurrent successor already reached a non-live status. Never
            // revert it back to `running` via `record_delegated_worker_restart_handoff`
            // and never clobber a `completed` or `interrupted` successor with a
            // synthetic `"failed"`/`"restarted"` settlement. For `failed`,
            // `cancelled`, or `truncated`, invoke idempotent settlement keyed on
            // `successor_attempt_id` so an already-notified assignment is a no-op
            // while an orphaned failure is never stranded in `running`.
            if matches!(status.as_str(), "failed" | "cancelled" | "truncated") {
                if let Some(worker_scope) = config_map
                    .get(super::super::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY)
                {
                    let worker_terminal = if status == "cancelled" {
                        "cancelled"
                    } else {
                        "failed"
                    };
                    super::super::tools::coordination_runtime::settle_delegated_worker_attempt(
                        &ctx.client,
                        ctx.owner_user_id,
                        conversation_id,
                        Some(&successor_attempt_id),
                        worker_scope,
                        worker_terminal,
                        "",
                        error_detail.as_deref().or(Some(fallback_error_code)),
                        &ctx.data_root,
                        None,
                    );
                }
            }
            super::execute_job::drain_next_queued_turn(ctx, conversation_id, &config_map);
        }
        RestartSuccessorOutcome::AlreadySettled => {
            super::execute_job::drain_next_queued_turn(ctx, conversation_id, &config_map);
        }
        RestartSuccessorOutcome::NotDispatched => {
            if let Some(worker_scope) = config_map
                .get(super::super::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY)
            {
                super::super::tools::coordination_runtime::settle_delegated_worker_attempt(
                    &ctx.client,
                    ctx.owner_user_id,
                    conversation_id,
                    Some(attempt_id),
                    worker_scope,
                    "failed",
                    "",
                    Some(fallback_error_code),
                    &ctx.data_root,
                    None,
                );
            }
            super::execute_job::drain_next_queued_turn(ctx, conversation_id, &config_map);
        }
    }
}

const RESTART_DISPATCH_SUFFIX: &str = ":dispatch";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RestartSuccessorOutcome {
    /// A live (`pending` or `running`) successor attempt exists and is
    /// dispatched (either freshly created/dispatched or adopted after a
    /// concurrent create).
    Live(String),
    /// A different successor attempt (`currentAttemptId != attempt_id`) already
    /// reached a non-live status (`completed`, `failed`, `cancelled`,
    /// `interrupted`, `truncated`).
    AlreadyTerminal {
        attempt_id: String,
        status: String,
        error_detail: Option<String>,
    },
    /// The same `attempt_id` is already settled as `completed` or `cancelled`,
    /// so callers must not overwrite the delegated worker assignment as failed.
    AlreadySettled,
    /// No successor was dispatched (ineligible shape, pause guard,
    /// unacknowledged later turns without a checkpointed `continue`, unresolved
    /// conflict, or storage/dispatch failure).
    NotDispatched,
}

enum ConflictResolution {
    Done(RestartSuccessorOutcome),
    Reissue {
        operation: &'static str,
        expected_revision: u64,
        command_id: String,
    },
}

struct RestartSuccessorTarget<'a> {
    conversation_id: &'a str,
    turn_id: &'a str,
    attempt_id: &'a str,
    config_map: &'a Map<String, Value>,
    successor_cfg: Value,
}

struct AttemptCreateRequest<'a> {
    operation: &'a str,
    expected_revision: u64,
    command_id: &'a str,
    allow_reissue: bool,
}

fn is_successor_create_conflict(code: &str) -> bool {
    matches!(
        code,
        "database_conflict"
            | "turn_projection_stale"
            | "turn_in_progress"
            | "turn_lane_advanced"
            | "turn_later_turns_unacknowledged"
    )
}

#[cfg(test)]
fn restart_initial_command_id(attempt_id: &str) -> String {
    successor_initial_command_id("restart-resume", attempt_id)
}

#[cfg(test)]
fn restart_reissue_command_id(
    target: &RestartSuccessorTarget<'_>,
    operation: &str,
    expected_revision: u64,
) -> String {
    successor_reissue_command_id("restart-resume", target, operation, expected_revision)
        .expect("test successor reissue command envelope must serialize")
}

fn successor_initial_command_id(prefix: &str, attempt_id: &str) -> String {
    tofu_bytes_util::command_id::bounded_command_id_with_suffix_budget(
        format!("{prefix}:{attempt_id}"),
        &format!("{prefix}:h:"),
        RESTART_DISPATCH_SUFFIX.len(),
        super::execute_job::MAX_RECEIPT_COMMAND_ID_BYTES,
    )
}

fn successor_reissue_command_id(
    prefix: &str,
    target: &RestartSuccessorTarget<'_>,
    operation: &str,
    expected_revision: u64,
) -> Result<String, serde_json::Error> {
    let mut envelope = json!({
        "conversation_id": target.conversation_id,
        "turn_id": target.turn_id,
        "attempt_id": target.attempt_id,
        "operation": operation,
        "expected_projection_revision": expected_revision,
        "config": &target.successor_cfg,
    });
    envelope.sort_all_objects();
    let digest = tofu_bytes_util::sha256_hex(&serde_json::to_vec(&envelope)?);
    let short_digest = digest.get(..16).unwrap_or(&digest);
    let candidate = format!(
        "{prefix}:{}:r{expected_revision}:{operation}:{short_digest}",
        target.attempt_id
    );
    Ok(
        if candidate.len() + RESTART_DISPATCH_SUFFIX.len()
            <= super::execute_job::MAX_RECEIPT_COMMAND_ID_BYTES
            && !candidate.bytes().any(|b| b.is_ascii_control())
        {
            candidate
        } else {
            format!("{prefix}:r:{digest}")
        },
    )
}

fn turn_resume_offerings(turn: &Value) -> (bool, bool, bool, bool) {
    let options = turn["settlement"]["resumeOptions"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let offers_continue = options
        .iter()
        .any(|option| option["operation"] == "continue");
    let offers_checkpoint_resume = options
        .iter()
        .any(|option| option["operation"] == "checkpoint_resume");
    let offers_regenerate = options
        .iter()
        .any(|option| option["operation"] == "regenerate");
    let offers_answer_guidance = options
        .iter()
        .any(|option| option["operation"] == "answer_guidance");
    (
        offers_continue,
        offers_checkpoint_resume,
        offers_regenerate,
        offers_answer_guidance,
    )
}

fn turn_source_unproduced(turn: &Value) -> bool {
    let projection = turn.get("projection").and_then(Value::as_object);
    let usage_rounds = |usage: Option<&Value>| {
        usage
            .and_then(|u| u.get("rounds"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    let usage_tokens = |usage: Option<&Value>| {
        usage
            .and_then(|u| u.get("totalTokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    let settlement_usage = turn.get("settlement").and_then(|s| s.get("usage"));
    let projection_usage = projection.and_then(|p| p.get("usage"));
    projection.is_some_and(|p| {
        p.get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty()
            && p.get("thinking")
                .and_then(Value::as_str)
                .unwrap_or("")
                .is_empty()
            && p.get("toolRounds")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty)
    }) && usage_rounds(settlement_usage) == 0
        && usage_rounds(projection_usage) == 0
        && usage_tokens(settlement_usage) == 0
        && usage_tokens(projection_usage) == 0
}

fn select_restart_resume_operation(
    turn: &Value,
    has_completed_checkpoint: bool,
) -> Option<&'static str> {
    let (offers_continue, offers_checkpoint_resume, offers_regenerate, offers_answer_guidance) =
        turn_resume_offerings(turn);
    if offers_answer_guidance
        || (!offers_continue && !offers_checkpoint_resume && !offers_regenerate)
    {
        return None;
    }
    if has_completed_checkpoint {
        if offers_continue {
            return Some("continue");
        }
        if offers_checkpoint_resume {
            return Some("checkpoint_resume");
        }
        return None;
    }
    // `continue` adopts the source Attempt's completed checkpoint in the
    // resident worker; without one it deterministically settles
    // `checkpoint_not_found`. Storage can advertise `continue` from the
    // projection alone when an interrupted attempt produced prose/thinking/tool
    // starts before its first checkpoint was committed (or a best-effort save
    // was refused), so never dispatch `continue` without a located completed
    // checkpoint. Regenerate replays cleanly from the original input when
    // storage advertises `regenerate` or when the source produced nothing
    // (including legacy settlements that omitted `regenerate`). A produced
    // legacy settlement offering only `continue` stands down cleanly.
    if offers_regenerate || turn_source_unproduced(turn) {
        Some("regenerate")
    } else {
        None
    }
}

fn attempt_error_detail(attempt: &Value) -> Option<String> {
    attempt
        .pointer("/error/code")
        .or_else(|| attempt.pointer("/error/kind"))
        .or_else(|| attempt.pointer("/error/detail"))
        .or_else(|| attempt.pointer("/error/message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn classify_non_dispatchable_attempt(
    existing_attempt_id: &str,
    attempt_doc: &Value,
    source_attempt_id: &str,
) -> Option<RestartSuccessorOutcome> {
    let status = str_field(attempt_doc, "status")?;
    let task_id = str_field(attempt_doc, "taskId")
        .map(str::trim)
        .unwrap_or("");
    match status {
        "pending" if task_id.is_empty() => None,
        "pending" | "running" => {
            eprintln!(
                "tofu-engine serve: info: restart successor {existing_attempt_id} for {source_attempt_id} is already {status} (taskId={task_id}); skipping duplicate dispatch"
            );
            Some(RestartSuccessorOutcome::Live(
                existing_attempt_id.to_owned(),
            ))
        }
        other if !other.is_empty() => {
            eprintln!(
                "tofu-engine serve: info: restart successor {existing_attempt_id} for {source_attempt_id} already reached status {other}; skipping duplicate dispatch"
            );
            Some(RestartSuccessorOutcome::AlreadyTerminal {
                attempt_id: existing_attempt_id.to_owned(),
                status: other.to_owned(),
                error_detail: attempt_error_detail(attempt_doc),
            })
        }
        _ => None,
    }
}

fn dispatch_or_verify_successor(
    ctx: &ServeContext,
    source_attempt_id: &str,
    successor_attempt_id: &str,
    dispatch_cmd: &str,
) -> RestartSuccessorOutcome {
    match dispatch_attempt_worker(
        &ctx.client,
        ctx.owner_user_id,
        successor_attempt_id,
        now_unix_ms(),
        dispatch_cmd,
    ) {
        Ok(resp) if !resp.is_null() => {
            RestartSuccessorOutcome::Live(successor_attempt_id.to_owned())
        }
        Ok(_) => {
            eprintln!(
                "tofu-engine serve: dispatch_attempt_worker({successor_attempt_id}) returned null for {source_attempt_id}"
            );
            RestartSuccessorOutcome::NotDispatched
        }
        Err(err) => {
            if err.code == "database_conflict" {
                if let Ok(rechecked) =
                    read_attempt(&ctx.client, ctx.owner_user_id, successor_attempt_id, false)
                {
                    if rechecked.is_object() {
                        if let Some(outcome) = classify_non_dispatchable_attempt(
                            successor_attempt_id,
                            &rechecked,
                            source_attempt_id,
                        ) {
                            return outcome;
                        }
                    }
                }
            }
            eprintln!(
                "tofu-engine serve: dispatch_attempt_worker({successor_attempt_id}) failed: {}: {}",
                err.code, err.message
            );
            RestartSuccessorOutcome::NotDispatched
        }
    }
}

fn reconcile_existing_successor(
    ctx: &ServeContext,
    source_attempt_id: &str,
    existing_attempt_id: &str,
    successor_cmd: &str,
    phase: &str,
) -> RestartSuccessorOutcome {
    let attempt_doc = match read_attempt(&ctx.client, ctx.owner_user_id, existing_attempt_id, false)
    {
        Ok(doc) if doc.is_object() => doc,
        Ok(other) => {
            eprintln!(
                "tofu-engine serve: restart successor {existing_attempt_id} for {source_attempt_id} missing during {phase} reconcile: {other}"
            );
            return RestartSuccessorOutcome::NotDispatched;
        }
        Err(err) => {
            eprintln!(
                "tofu-engine serve: read_attempt({existing_attempt_id}) during {phase} reconcile for {source_attempt_id} failed: {}: {}",
                err.code, err.message
            );
            return RestartSuccessorOutcome::NotDispatched;
        }
    };
    if let Some(outcome) =
        classify_non_dispatchable_attempt(existing_attempt_id, &attempt_doc, source_attempt_id)
    {
        return outcome;
    }
    if str_field(&attempt_doc, "status") != Some("pending") {
        eprintln!(
            "tofu-engine serve: restart successor {existing_attempt_id} for {source_attempt_id} has missing status during {phase} reconcile; standing down"
        );
        return RestartSuccessorOutcome::NotDispatched;
    }
    let dispatch_cmd = format!("{successor_cmd}{RESTART_DISPATCH_SUFFIX}");
    eprintln!(
        "tofu-engine serve: info: restart successor {existing_attempt_id} for {source_attempt_id} already exists as unbound pending; dispatching"
    );
    dispatch_or_verify_successor(ctx, source_attempt_id, existing_attempt_id, &dispatch_cmd)
}

fn reconcile_successor_create_conflict(
    ctx: &ServeContext,
    prefix: &str,
    target: &RestartSuccessorTarget<'_>,
    req: &AttemptCreateRequest<'_>,
    has_completed_checkpoint: &mut bool,
    err: &StoreError,
) -> ConflictResolution {
    let refreshed_turn = match read_turn_record(
        &ctx.client,
        ctx.owner_user_id,
        target.conversation_id,
        target.turn_id,
    ) {
        Ok(turn) if turn.is_object() => turn,
        Ok(other) => {
            eprintln!(
                "tofu-engine serve: create_successor_attempt for {} failed: {}: {} (re-read returned {other})",
                target.attempt_id, err.code, err.message
            );
            return ConflictResolution::Done(RestartSuccessorOutcome::NotDispatched);
        }
        Err(read_err) => {
            eprintln!(
                "tofu-engine serve: create_successor_attempt for {} failed: {}: {} (re-read failed: {}: {})",
                target.attempt_id, err.code, err.message, read_err.code, read_err.message
            );
            return ConflictResolution::Done(RestartSuccessorOutcome::NotDispatched);
        }
    };

    let current_attempt_id =
        str_field(&refreshed_turn, "currentAttemptId").filter(|s| !s.is_empty());

    // Case A: a concurrent caller already created a successor attempt.
    if let Some(existing) = current_attempt_id.filter(|id| *id != target.attempt_id) {
        return ConflictResolution::Done(reconcile_existing_successor(
            ctx,
            target.attempt_id,
            existing,
            req.command_id,
            "conflict",
        ));
    }

    let turn_status = str_field(&refreshed_turn, "status");
    let turn_already_settled = matches!(turn_status, Some("completed" | "cancelled"));
    if current_attempt_id != Some(target.attempt_id) {
        if turn_already_settled {
            eprintln!(
                "tofu-engine serve: info: restart successor for {} standing down after {}: turn already {} (no currentAttemptId)",
                target.attempt_id,
                err.code,
                turn_status.unwrap_or("settled")
            );
            return ConflictResolution::Done(RestartSuccessorOutcome::AlreadySettled);
        }
        eprintln!(
            "tofu-engine serve: create_successor_attempt for {} failed: {}: {}",
            target.attempt_id, err.code, err.message
        );
        return ConflictResolution::Done(RestartSuccessorOutcome::NotDispatched);
    }

    let (offers_continue, offers_checkpoint_resume, offers_regenerate, offers_answer_guidance) =
        turn_resume_offerings(&refreshed_turn);

    // Case C: same attempt is already settled/cancelled or offers no resume op.
    if turn_already_settled
        || offers_answer_guidance
        || (!offers_continue && !offers_checkpoint_resume && !offers_regenerate)
    {
        eprintln!(
            "tofu-engine serve: info: restart successor for {} standing down after {}: turn no longer eligible (status={})",
            target.attempt_id,
            err.code,
            turn_status.unwrap_or("unknown")
        );
        let outcome = if turn_already_settled {
            RestartSuccessorOutcome::AlreadySettled
        } else {
            RestartSuccessorOutcome::NotDispatched
        };
        return ConflictResolution::Done(outcome);
    }

    // Case B (later turns): never silently discard later turns; only fall back
    // from `regenerate` to an in-place checkpoint resume (`continue` /
    // `checkpoint_resume`) when offered and backed by a completed checkpoint
    // (appending a later turn does not bump this turn's `projectionRevision`,
    // so check before requiring strict revision advance).
    if err.code == "turn_later_turns_unacknowledged" {
        let in_place_op = if offers_continue {
            Some("continue")
        } else if offers_checkpoint_resume {
            Some("checkpoint_resume")
        } else {
            None
        };
        if req.allow_reissue
            && !matches!(req.operation, "continue" | "checkpoint_resume")
            && in_place_op.is_some()
        {
            if !*has_completed_checkpoint {
                *has_completed_checkpoint = locate_source_checkpoint_archive(
                    &ctx.client,
                    ctx.owner_user_id,
                    target.conversation_id,
                    target.turn_id,
                    target.attempt_id,
                    target.config_map,
                )
                .is_some();
            }
            if *has_completed_checkpoint {
                if let (Some(next_op), Some(next_revision)) = (
                    in_place_op,
                    refreshed_turn["projectionRevision"]
                        .as_u64()
                        .filter(|r| *r >= req.expected_revision),
                ) {
                    let Ok(command_id) =
                        successor_reissue_command_id(prefix, target, next_op, next_revision)
                    else {
                        return ConflictResolution::Done(RestartSuccessorOutcome::NotDispatched);
                    };
                    eprintln!(
                        "tofu-engine serve: info: restart successor for {} switching from {} to {next_op} after turn_later_turns_unacknowledged (rev={next_revision})",
                        target.attempt_id, req.operation
                    );
                    return ConflictResolution::Reissue {
                        operation: next_op,
                        expected_revision: next_revision,
                        command_id,
                    };
                }
            }
        }
        eprintln!(
            "tofu-engine serve: info: restart successor for {} standing down after turn_later_turns_unacknowledged (refusing to discard later turns; offers_continue={offers_continue}; offers_checkpoint_resume={offers_checkpoint_resume})",
            target.attempt_id
        );
        return ConflictResolution::Done(RestartSuccessorOutcome::NotDispatched);
    }

    // Case B (stale revision): same attempt and strictly advancing revision.
    // Re-issue once with a payload-bound deterministic `command_id` (no magic
    // retry-count knob).
    if req.allow_reissue && !matches!(turn_status, Some("pending" | "running")) {
        if let Some(next_revision) = refreshed_turn["projectionRevision"]
            .as_u64()
            .filter(|r| *r > req.expected_revision)
        {
            if !*has_completed_checkpoint {
                *has_completed_checkpoint = locate_source_checkpoint_archive(
                    &ctx.client,
                    ctx.owner_user_id,
                    target.conversation_id,
                    target.turn_id,
                    target.attempt_id,
                    target.config_map,
                )
                .is_some();
            }
            let Some(next_operation) =
                select_restart_resume_operation(&refreshed_turn, *has_completed_checkpoint)
            else {
                eprintln!(
                    "tofu-engine serve: info: restart successor for {} standing down after {}: refreshed turn offers no eligible resume operation",
                    target.attempt_id, err.code
                );
                return ConflictResolution::Done(RestartSuccessorOutcome::NotDispatched);
            };
            let Ok(command_id) =
                successor_reissue_command_id(prefix, target, next_operation, next_revision)
            else {
                return ConflictResolution::Done(RestartSuccessorOutcome::NotDispatched);
            };
            eprintln!(
                "tofu-engine serve: info: restart successor for {} retrying once after {} on revision {} -> {} (op={next_operation})",
                target.attempt_id, err.code, req.expected_revision, next_revision
            );
            return ConflictResolution::Reissue {
                operation: next_operation,
                expected_revision: next_revision,
                command_id,
            };
        }
    }

    // Case D: unresolved conflict (revision did not advance, attempt still
    // live, or single re-issue already exhausted). Fail closed.
    eprintln!(
        "tofu-engine serve: create_successor_attempt for {} failed: {}: {}",
        target.attempt_id, err.code, err.message
    );
    ConflictResolution::Done(RestartSuccessorOutcome::NotDispatched)
}

/// Test-only `Option<String>` adapter over
/// [`dispatch_or_reconcile_restart_successor`]; production callers match
/// [`RestartSuccessorOutcome`] directly so already-terminal and already-settled
/// outcomes are never collapsed into a live handoff or a synthetic failure.
#[cfg(test)]
fn try_dispatch_restart_successor(
    ctx: &ServeContext,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
    fallback_projection_revision: Option<u64>,
    config_map: &Map<String, Value>,
) -> Option<String> {
    match dispatch_or_reconcile_restart_successor(
        ctx,
        conversation_id,
        turn_id,
        attempt_id,
        fallback_projection_revision,
        config_map,
    ) {
        RestartSuccessorOutcome::Live(id) => Some(id),
        RestartSuccessorOutcome::AlreadyTerminal {
            attempt_id: id,
            status,
            ..
        } if status == "completed" => Some(id),
        RestartSuccessorOutcome::AlreadyTerminal { .. }
        | RestartSuccessorOutcome::AlreadySettled
        | RestartSuccessorOutcome::NotDispatched => None,
    }
}

/// Shared eligibility + creation + dispatch helper for resuming a
/// restart-interrupted Attempt (`recover_crashed_running_attempt` and
/// `PLANNED_RESTART` seamless worker handoff in `execute_job.rs`).
pub(super) fn dispatch_or_reconcile_restart_successor(
    ctx: &ServeContext,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
    fallback_projection_revision: Option<u64>,
    config_map: &Map<String, Value>,
) -> RestartSuccessorOutcome {
    dispatch_or_reconcile_successor_inner(
        ctx,
        "restart-resume",
        conversation_id,
        turn_id,
        attempt_id,
        fallback_projection_revision,
        config_map,
        None,
    )
}

/// Schedule a deferred background recovery successor for a non-interactive Turn
/// whose entire supply fleet hit a known upstream quota reset (`wake_at_ms`).
/// Reuses the exact same durable successor + `worker_job.defer` lifecycle as
/// planned-restart continuation so zero worker threads block during long waits.
#[allow(clippy::too_many_arguments)]
pub(super) fn dispatch_supply_recovery_successor(
    ctx: &ServeContext,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
    fallback_projection_revision: Option<u64>,
    config_map: &Map<String, Value>,
    wake_at_ms: u64,
    routing_revision: u64,
) -> RestartSuccessorOutcome {
    let mut overrides = Map::new();
    overrides.insert(
        super::execute_job::SUPPLY_RESUME_AFTER_MS_KEY.to_owned(),
        json!(wake_at_ms),
    );
    overrides.insert(
        super::execute_job::SUPPLY_RESUME_ROUTING_REVISION_KEY.to_owned(),
        json!(routing_revision),
    );
    overrides.insert(
        super::execute_job::SUPPLY_RESUME_SOURCE_ATTEMPT_KEY.to_owned(),
        json!(attempt_id),
    );
    dispatch_or_reconcile_successor_inner(
        ctx,
        "supply-resume",
        conversation_id,
        turn_id,
        attempt_id,
        fallback_projection_revision,
        config_map,
        Some(&overrides),
    )
}

#[allow(clippy::too_many_arguments)]
fn dispatch_or_reconcile_successor_inner(
    ctx: &ServeContext,
    cmd_prefix: &str,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
    fallback_projection_revision: Option<u64>,
    config_map: &Map<String, Value>,
    config_overrides: Option<&Map<String, Value>>,
) -> RestartSuccessorOutcome {
    let config_value = Value::Object(config_map.clone());
    let project_dispatch = config_map.contains_key(PROJECT_DISPATCH_ADMISSION_KEY);
    let external_runtime = antigravity::selected(&config_value)
        || config_map
            .get("externalRuntime")
            .is_some_and(|value| !value.is_null());
    // An attended Coordinator Turn carries `_coordinatorReportScope`; storage's
    // `coordinator_report::successor_scope` strictly forbids unattended
    // takeover without a verified human `dispatch_principal` (R9). Skip
    // unattended successor creation cleanly instead of hitting deterministic
    // `database_conflict` and stranding subsequent queued turns.
    let attended_coordinator_scope =
        config_map.contains_key(tofu_contracts::coordinator_report::ATTEMPT_SCOPE);
    if project_dispatch
        || external_runtime
        || attended_coordinator_scope
        || attended_limits::from_saved_config(&config_value, ctx.owner_user_id).is_some()
    {
        return RestartSuccessorOutcome::NotDispatched;
    }

    if let Some(ref guard) = ctx.auto_resume_pause_guard {
        eprintln!(
            "tofu-engine serve: auto-resume standing down for {attempt_id} ({guard}); waiting for manual Continue"
        );
        return RestartSuccessorOutcome::NotDispatched;
    }

    // The settled owner may have selected a required human answer. A resident
    // takeover cannot synthesize the owner action or reissue its model call.
    let Ok(retired_turn) =
        read_turn_record(&ctx.client, ctx.owner_user_id, conversation_id, turn_id)
    else {
        return RestartSuccessorOutcome::NotDispatched;
    };
    if !retired_turn.is_object() {
        return RestartSuccessorOutcome::NotDispatched;
    }

    let initial_cmd = successor_initial_command_id(cmd_prefix, attempt_id);
    if let Some(existing) =
        str_field(&retired_turn, "currentAttemptId").filter(|s| !s.is_empty() && *s != attempt_id)
    {
        return reconcile_existing_successor(ctx, attempt_id, existing, &initial_cmd, "pre-create");
    }

    let initial_status = str_field(&retired_turn, "status");
    if matches!(initial_status, Some("completed" | "cancelled")) {
        eprintln!(
            "tofu-engine serve: info: restart successor for {attempt_id} skipped; turn already {}",
            initial_status.unwrap_or("settled")
        );
        return RestartSuccessorOutcome::AlreadySettled;
    }

    let (offers_continue, offers_checkpoint_resume, offers_regenerate, offers_answer_guidance) =
        turn_resume_offerings(&retired_turn);
    if offers_answer_guidance
        || (!offers_continue && !offers_checkpoint_resume && !offers_regenerate)
    {
        return RestartSuccessorOutcome::NotDispatched;
    }
    let mut has_completed_checkpoint = locate_source_checkpoint_archive(
        &ctx.client,
        ctx.owner_user_id,
        conversation_id,
        turn_id,
        attempt_id,
        config_map,
    )
    .is_some();
    let Some(mut resume_operation) =
        select_restart_resume_operation(&retired_turn, has_completed_checkpoint)
    else {
        return RestartSuccessorOutcome::NotDispatched;
    };
    let Some(mut expected_revision) = retired_turn["projectionRevision"]
        .as_u64()
        .or(fallback_projection_revision)
    else {
        return RestartSuccessorOutcome::NotDispatched;
    };

    let mut successor_cfg = sanitize_successor_config(config_map);
    if let (Some(overrides), Some(obj)) = (config_overrides, successor_cfg.as_object_mut()) {
        for (k, v) in overrides {
            obj.insert(k.clone(), v.clone());
        }
    }
    let target = RestartSuccessorTarget {
        conversation_id,
        turn_id,
        attempt_id,
        config_map,
        successor_cfg,
    };
    let mut successor_cmd = initial_cmd;
    let mut allow_reissue = true;

    loop {
        let created = match create_successor_attempt(
            &ctx.client,
            ctx.owner_user_id,
            conversation_id,
            turn_id,
            resume_operation,
            expected_revision,
            target.successor_cfg.clone(),
            &successor_cmd,
        ) {
            Ok(val) => val,
            Err(err) if is_successor_create_conflict(&err.code) => {
                let req = AttemptCreateRequest {
                    operation: resume_operation,
                    expected_revision,
                    command_id: &successor_cmd,
                    allow_reissue,
                };
                match reconcile_successor_create_conflict(
                    ctx,
                    cmd_prefix,
                    &target,
                    &req,
                    &mut has_completed_checkpoint,
                    &err,
                ) {
                    ConflictResolution::Done(outcome) => return outcome,
                    ConflictResolution::Reissue {
                        operation,
                        expected_revision: next_revision,
                        command_id,
                    } => {
                        resume_operation = operation;
                        expected_revision = next_revision;
                        successor_cmd = command_id;
                        allow_reissue = false;
                        continue;
                    }
                }
            }
            Err(err) => {
                eprintln!(
                    "tofu-engine serve: create_successor_attempt for {attempt_id} failed: {}: {}",
                    err.code, err.message
                );
                return RestartSuccessorOutcome::NotDispatched;
            }
        };
        let Some(successor_attempt_id) = created
            .get("attempt")
            .and_then(|a| a.get("attemptId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            eprintln!(
                "tofu-engine serve: create_successor_attempt returned no attemptId: {created}"
            );
            return RestartSuccessorOutcome::NotDispatched;
        };
        if let Some(attempt_doc) = created.get("attempt").filter(|a| a.get("status").is_some()) {
            if let Some(outcome) =
                classify_non_dispatchable_attempt(&successor_attempt_id, attempt_doc, attempt_id)
            {
                return outcome;
            }
        }
        let dispatch_cmd = format!("{successor_cmd}{RESTART_DISPATCH_SUFFIX}");
        return dispatch_or_verify_successor(ctx, attempt_id, &successor_attempt_id, &dispatch_cmd);
    }
}

#[cfg(test)]
mod attended_usage_tests {
    use super::*;

    fn round_start(round: u32) -> Value {
        json!({"type": "round_start", "roundNum": round})
    }

    fn round_usage(round: u32) -> Value {
        json!({
            "type": "round_usage", "roundNum": round, "tag": format!("R{round}"),
            "model": "gpt-4.1",
            "usage": {"prompt_tokens": 90, "completion_tokens": 10,
                      "estimated_cost_usd": 0.5},
        })
    }

    fn paid_round(round: u32) -> Vec<Value> {
        vec![
            round_start(round),
            round_usage(round),
            json!({"type": "round_end", "roundNum": round, "reason": "tool_calls"}),
        ]
    }

    #[test]
    fn routine_announce_reset_after_the_receipt_keeps_the_paid_record() {
        // `announce_tools` emits delta_reset(discard=false) on every tool
        // round, after `record_reply_usage`; it is presentation, not usage.
        let mut events = paid_round(1);
        events.insert(
            2,
            json!({"type": "delta_reset", "roundNum": 1, "discard": false, "contentEpoch": 1}),
        );
        events.extend(paid_round(2));
        let usage = attended_checkpoint_usage(&events).expect("paid rounds must match");
        assert_eq!(usage.rounds, 2);
        assert_eq!(usage.input_tokens, 180);
        assert_eq!(usage.estimated_cost_usd, 1.0);
    }

    #[test]
    fn a_discarded_partial_stream_still_refuses_the_checkpoint() {
        let mut events = paid_round(1);
        events.push(json!({"type": "delta_reset", "roundNum": 2, "discard": true}));
        assert_eq!(
            attended_checkpoint_usage_checked(&events),
            Err(AttendedUsageRefusal::DiscardedPartialStream)
        );
        assert_eq!(attended_checkpoint_usage(&events), None);
    }

    #[test]
    fn a_user_stopped_trailing_round_needs_no_receipt() {
        // settle_stopped closes the in-flight round as aborted with no
        // usage entry; the session settled it and marked no incompleteness.
        let mut events = paid_round(1);
        events.push(round_start(2));
        events.push(json!({"type": "round_end", "roundNum": 2, "reason": "aborted"}));
        events.push(json!({"type": "done", "finishReason": "aborted"}));
        let usage = attended_checkpoint_usage_checked(&events).expect("stopped tail must match");
        assert_eq!(usage.rounds, 1);
        assert_eq!(usage.input_tokens, 90);
    }

    #[test]
    fn a_crashed_trailing_round_without_round_end_still_refuses() {
        let mut events = paid_round(1);
        events.push(round_start(2));
        assert_eq!(
            attended_checkpoint_usage_checked(&events),
            Err(AttendedUsageRefusal::UnclosedTrailingRound { round: 2 })
        );
        assert_eq!(attended_checkpoint_usage(&events), None);
    }

    #[test]
    fn a_failed_trailing_round_without_a_receipt_still_refuses() {
        let mut events = paid_round(1);
        events.push(round_start(2));
        events.push(json!({"type": "round_end", "roundNum": 2, "reason": "error"}));
        assert_eq!(
            attended_checkpoint_usage_checked(&events),
            Err(AttendedUsageRefusal::UnclosedTrailingRound { round: 2 })
        );
        assert_eq!(attended_checkpoint_usage(&events), None);
    }

    #[test]
    fn a_cleanly_settled_unbilled_429_or_quota_trailing_round_preserves_paid_rounds() {
        for kind in [
            "ratelimit",
            "quota",
            "permission",
            "network",
            "upstream_error",
        ] {
            let mut events = paid_round(1);
            events.push(round_start(2));
            events.push(json!({"type": "round_end", "roundNum": 2, "reason": "error"}));
            events.push(json!({
                "type": "done",
                "finishReason": "error",
                "error": {"kind": kind, "detail": "HTTP 429"}
            }));
            let usage = attended_checkpoint_usage_checked(&events).unwrap_or_else(|e| {
                panic!("clean pre-response {kind} should preserve paid usage: {e:?}")
            });
            assert_eq!(usage.rounds, 1);
            assert_eq!(usage.input_tokens, 90);
        }

        // Ambiguous mid-stream / timeout / delivery_unknown failures MUST still refuse.
        for (kind, detail) in [
            ("premature_close", "stream dropped mid-reply"),
            ("timeout", "read timed out"),
            ("abnormal_stop", "empty stop"),
            ("network", "delivery_unknown: request body sent"),
        ] {
            let mut events = paid_round(1);
            events.push(round_start(2));
            events.push(json!({"type": "round_end", "roundNum": 2, "reason": "error"}));
            events.push(json!({
                "type": "done",
                "finishReason": "error",
                "error": {"kind": kind, "detail": detail}
            }));
            assert_eq!(
                attended_checkpoint_usage_checked(&events),
                Err(AttendedUsageRefusal::UnclosedTrailingRound { round: 2 }),
                "ambiguous {kind} ({detail}) must still refuse"
            );
        }

        // A trailing round that already streamed deltas before failing MUST still refuse.
        let mut partial = paid_round(1);
        partial.push(round_start(2));
        partial.push(json!({"type": "delta", "content": "partial"}));
        partial.push(json!({"type": "round_end", "roundNum": 2, "reason": "error"}));
        partial.push(json!({
            "type": "done",
            "finishReason": "error",
            "error": {"kind": "ratelimit", "detail": "429"}
        }));
        assert_eq!(
            attended_checkpoint_usage_checked(&partial),
            Err(AttendedUsageRefusal::UnclosedTrailingRound { round: 2 })
        );
    }

    #[test]
    fn fallback_and_retry_resets_still_refuse_the_checkpoint() {
        for reset in ["model_fallback", "retry_reset"] {
            let mut events = paid_round(1);
            events.push(json!({"type": reset, "roundNum": 2}));
            assert_eq!(
                attended_checkpoint_usage_checked(&events),
                Err(AttendedUsageRefusal::ResetDisallowed(reset)),
                "{reset} must refuse with exact reset reason"
            );
            assert_eq!(attended_checkpoint_usage(&events), None);
        }
    }

    #[test]
    fn attended_recovery_usage_preserves_multi_hop_prior_usage_and_still_refuses_unclosed_source() {
        let mut prior = TurnUsageTotals::default();
        prior.record_round(
            1,
            "gpt-4.1",
            "R1",
            &json!({"prompt_tokens": 200, "completion_tokens": 30}),
        );
        prior.record_round(
            2,
            "gpt-4.1",
            "R2",
            &json!({"prompt_tokens": 90, "completion_tokens": 10}),
        );
        let mk_view = |source_events: Vec<Value>| AdoptedRecoveryView {
            lineage: crate::engine::recovery::AcceptedRecoveryLineage {
                owner_user_id: 1,
                conversation_id: "conv-multi".into(),
                turn_id: "turn-multi".into(),
                successor_attempt_id: "att-3".into(),
                successor_task_id: "conversation-attempt:att-3".into(),
                successor_operation: "continue".into(),
                source_attempt_id: "att-2".into(),
                source_task_id: "conversation-attempt:att-2".into(),
                source_status: "interrupted".into(),
                source_cause: "server_restart".into(),
                source_inherits_working_view: true,
            },
            claim: WorkerClaim {
                worker_id: "w".into(),
                fencing_token: 1,
            },
            archive_id: "ckpt-att-2".into(),
            checkpoint_receipt: json!({}),
            messages: Vec::new(),
            prior_turn_tool_count: 0,
            tool_round_count: 0,
            committed_content: String::new(),
            committed_thinking: String::new(),
            attempt_tool_rounds: 0,
            settled_tools: Vec::new(),
            adopted_tool_rounds: Vec::new(),
            announced_without_entry: Vec::new(),
            interrupted_effects: Vec::new(),
            source_events,
            guidance: None,
            rolled_back: Vec::new(),
            bg_command_injects: Vec::new(),
            prior_fallback_from: None,
            prior_fallback_model: None,
            prior_fallback_kind: None,
            prior_fallback_reason: None,
            prior_activity_timeline: None,
            prior_usage: prior.clone(),
            prior_timing: RecoveredTimingHistory::default(),
            projection_revision: 10,
        };

        let usage = attended_recovery_usage(&mk_view(paid_round(1))).unwrap();
        assert_eq!(usage.rounds, 2);
        assert_eq!(usage.input_tokens, 290);
        assert_eq!(usage.output_tokens, 40);
        assert_eq!(usage.api_rounds.len(), 2);

        // Unclosed trailing round on Attempt 2 -> STILL fails closed (`None`).
        let mut bad_events = paid_round(1);
        bad_events.push(round_start(2));
        assert_eq!(attended_recovery_usage(&mk_view(bad_events)), None);
    }

    #[test]
    fn oauth_multi_account_supply_cooldown_does_not_poison_shared_credential() {
        let now_s = 1_800_000_000.0;
        let until_ms = 1_800_003_600_000u64;
        let mut health = tofu_model_routing::health::HealthTable::new(1024, 3600.0);
        record_credential_supply_unavailable(
            &mut health,
            "cred:oauth_codex:cred-shared:acct-A",
            until_ms,
            now_s,
            "usage_limit_reached",
        );
        assert!(health.target_unavailable(
            &tofu_model_routing::health::HealthTarget::new(
                "subscription_account",
                "acct-A",
                "oauth_codex"
            ),
            now_s,
        ));
        assert!(!health.target_unavailable(
            &tofu_model_routing::health::HealthTarget::new("credential", "cred-shared", ""),
            now_s,
        ));
        assert!(!health.target_unavailable(
            &tofu_model_routing::health::HealthTarget::new(
                "subscription_account",
                "acct-B",
                "oauth_codex"
            ),
            now_s,
        ));

        // Token-plan credential marks both credential and account scopes.
        record_credential_supply_unavailable(
            &mut health,
            "cred:bailian_token_plan:cred-tp:bailian_token_plan:cred-tp",
            until_ms,
            now_s,
            "insufficient_quota",
        );
        assert!(health.target_unavailable(
            &tofu_model_routing::health::HealthTarget::new("credential", "cred-tp", ""),
            now_s,
        ));
        assert!(health.target_unavailable(
            &tofu_model_routing::health::HealthTarget::new(
                "subscription_account",
                "bailian_token_plan:cred-tp",
                "bailian_token_plan"
            ),
            now_s,
        ));
    }

    #[test]
    fn record_credential_supply_unavailable_parses_local_cli_standard_and_malformed_ids() {
        use tofu_model_routing::health::{HealthTable, HealthTarget};

        let now_s = 1_800_000_000.0;
        let until_ms = 1_800_003_600_000u64;

        let mut health = HealthTable::new(1024, 3600.0);
        record_credential_supply_unavailable(
            &mut health,
            "cred:local_cli:antigravity:c1:a1",
            until_ms,
            now_s,
            "quota_exhausted",
        );
        assert!(health.target_unavailable(&HealthTarget::new("credential", "c1", ""), now_s));
        assert!(health.target_unavailable(
            &HealthTarget::new("subscription_account", "a1", "local_cli:antigravity"),
            now_s,
        ));
        assert!(
            !health.target_unavailable(&HealthTarget::new("credential", "antigravity", ""), now_s)
        );
        assert!(!health.target_unavailable(
            &HealthTarget::new("subscription_account", "c1:a1", "local_cli"),
            now_s,
        ));

        let mut health_oc = HealthTable::new(1024, 3600.0);
        record_credential_supply_unavailable(
            &mut health_oc,
            "cred:local_cli:opencode:c1:",
            until_ms,
            now_s,
            "",
        );
        assert!(health_oc.target_unavailable(&HealthTarget::new("credential", "c1", ""), now_s));
        assert!(
            !health_oc.target_unavailable(&HealthTarget::new("credential", "opencode", ""), now_s)
        );
        assert!(!health_oc.target_unavailable(
            &HealthTarget::new("subscription_account", "c1:", "local_cli"),
            now_s,
        ));

        let mut health_std = HealthTable::new(1024, 3600.0);
        record_credential_supply_unavailable(
            &mut health_std,
            "cred:openai:c2:a2",
            until_ms,
            now_s,
            "insufficient_quota",
        );
        assert!(health_std.target_unavailable(&HealthTarget::new("credential", "c2", ""), now_s));
        assert!(health_std.target_unavailable(
            &HealthTarget::new("subscription_account", "a2", "openai"),
            now_s,
        ));

        let mut health_bad = HealthTable::new(1024, 3600.0);
        for malformed in [
            "",
            "cred:",
            "cred:openai",
            "cred::cm:am",
            "cred:local_cli:",
            "cred:local_cli:antigravity",
            "cred:local_cli::cm:am",
            "other:openai:cm:am",
        ] {
            record_credential_supply_unavailable(
                &mut health_bad,
                malformed,
                until_ms,
                now_s,
                "insufficient_quota",
            );
        }
        assert!(!health_bad.target_unavailable(&HealthTarget::new("credential", "cm", ""), now_s));
        assert!(!health_bad
            .target_unavailable(&HealthTarget::new("credential", "antigravity", ""), now_s,));
        assert!(!health_bad.target_unavailable(
            &HealthTarget::new("subscription_account", "am", "openai"),
            now_s,
        ));
        assert!(!health_bad.target_unavailable(
            &HealthTarget::new("subscription_account", "am", "local_cli:"),
            now_s,
        ));
    }

    #[cfg(unix)]
    #[test]
    fn explicit_fallback_model_is_filtered_after_hydrating_exhausted_supply_ledger() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixStream;
        use tofu_db::daemon::{serve_supervised, DaemonConfig};
        use tofu_db::engine::Engine;
        use tofu_storage_client::{ClientConfig, KnownCredentialRedactor};

        const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
        let owner = 11u64;
        let root_path = std::env::temp_dir().join(format!(
            "tofu-bootstrap-fb-test-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        std::fs::create_dir_all(root_path.join("config")).unwrap();
        let db_dir = root_path.join("tofudb");
        drop(Engine::initialize(&db_dir).unwrap());
        let config = DaemonConfig::new(&db_dir, owner, Some(1), &mut SECRET.to_vec()).unwrap();
        let (lease, reader) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        let port = readiness["port"].as_u64().unwrap() as u16;
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new("127.0.0.1", port, SECRET, owner, Some(1)))
                .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));

        let doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [{"creator_id": "local", "name": "Local"}],
            "models": [
                {"creator_id": "local", "model_id": "model-primary", "display_name": "Primary", "capabilities": ["text"], "context_window": 128000, "quality_rank": 1.0, "registration_state": "ready"},
                {"creator_id": "local", "model_id": "model-fallback-dead", "display_name": "Fallback Dead", "capabilities": ["text"], "context_window": 16000, "quality_rank": 2.0, "registration_state": "ready"},
                {"creator_id": "local", "model_id": "model-fallback-split", "display_name": "Fallback Split", "capabilities": ["text"], "context_window": 64000, "quality_rank": 3.0, "registration_state": "ready"}
            ],
            "providers": [
                {"provider_id": "prov-primary", "name": "Primary", "scope": "local"},
                {"provider_id": "prov-dead", "name": "Dead", "scope": "local"},
                {"provider_id": "prov-healthy", "name": "Healthy", "scope": "local"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-p", "provider_id": "prov-primary", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa-d", "provider_id": "prov-dead", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa-h", "provider_id": "prov-healthy", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c-p", "provider_access_id": "pa-p", "base_url": "http://127.0.0.1:18001/v1", "protocol": "local_serve", "enabled": true, "priority": 1, "extra_headers": {}},
                {"connection_id": "c-d", "provider_access_id": "pa-d", "base_url": "http://127.0.0.1:18002/v1", "protocol": "local_serve", "enabled": true, "priority": 1, "extra_headers": {}},
                {"connection_id": "c-h", "provider_access_id": "pa-h", "base_url": "http://127.0.0.1:18003/v1", "protocol": "local_serve", "enabled": true, "priority": 2, "extra_headers": {}}
            ],
            "credentials": [
                {"credential_id": "cred-p", "provider_access_id": "pa-p", "kind": "local_identity", "secret_reference": "", "enabled": true, "authorization": {"connection_ids": ["c-p"], "models": [{"creator_id": "local", "model_id": "model-primary"}]}, "quota_policy": {}},
                {"credential_id": "cred-dead", "provider_access_id": "pa-d", "kind": "local_identity", "secret_reference": "", "enabled": true, "authorization": {"connection_ids": ["c-d"], "models": [{"creator_id": "local", "model_id": "model-fallback-dead"}, {"creator_id": "local", "model_id": "model-fallback-split"}]}, "quota_policy": {}},
                {"credential_id": "cred-healthy", "provider_access_id": "pa-h", "kind": "local_identity", "secret_reference": "", "enabled": true, "authorization": {"connection_ids": ["c-h"], "models": [{"creator_id": "local", "model_id": "model-fallback-split"}]}, "quota_policy": {}}
            ],
            "offerings": [
                {"offering_id": "o-p", "provider_access_id": "pa-p", "identity_state": "confirmed", "model": {"creator_id": "local", "model_id": "model-primary"}, "enabled": true, "stale": false, "capabilities": ["text"], "context_window": 128000, "priority": 1, "actual_pricing": {"currency": "USD", "unit": "per_million_tokens", "input": 0, "output": 0, "cache_read": 0, "cache_write": 0}},
                {"offering_id": "o-d", "provider_access_id": "pa-d", "identity_state": "confirmed", "model": {"creator_id": "local", "model_id": "model-fallback-dead"}, "enabled": true, "stale": false, "capabilities": ["text"], "context_window": 16000, "priority": 1, "actual_pricing": {"currency": "USD", "unit": "per_million_tokens", "input": 0, "output": 0, "cache_read": 0, "cache_write": 0}},
                {"offering_id": "o-sd", "provider_access_id": "pa-d", "identity_state": "confirmed", "model": {"creator_id": "local", "model_id": "model-fallback-split"}, "enabled": true, "stale": false, "capabilities": ["text"], "context_window": 16000, "priority": 1, "actual_pricing": {"currency": "USD", "unit": "per_million_tokens", "input": 0, "output": 0, "cache_read": 0, "cache_write": 0}},
                {"offering_id": "o-sh", "provider_access_id": "pa-h", "identity_state": "confirmed", "model": {"creator_id": "local", "model_id": "model-fallback-split"}, "enabled": true, "stale": false, "capabilities": ["text"], "context_window": 64000, "priority": 2, "actual_pricing": {"currency": "USD", "unit": "per_million_tokens", "input": 0, "output": 0, "cache_read": 0, "cache_write": 0}}
            ],
            "deployments": [
                {"deployment_id": "d-p", "offering_id": "o-p", "connection_id": "c-p", "wire_model_id": "model-primary", "priority": 1, "max_output_tokens": 1024, "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-d", "offering_id": "o-d", "connection_id": "c-d", "wire_model_id": "model-fallback-dead", "priority": 1, "max_output_tokens": 1024, "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-sd", "offering_id": "o-sd", "connection_id": "c-d", "wire_model_id": "model-fallback-split", "priority": 1, "max_output_tokens": 1024, "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-sh", "offering_id": "o-sh", "connection_id": "c-h", "wire_model_id": "model-fallback-split", "priority": 2, "max_output_tokens": 1024, "identity_confidence": "high", "probe_status": "passed"}
            ],
            "revocation_history": []
        });
        client
            .command(
                "model_routing.commit",
                json!({
                    "owner_user_id": owner,
                    "tenant_id": "",
                    "expected_revision": 0,
                    "document": doc,
                    "updated_at": 10.0,
                })
                .as_object(),
                Some("commit-bootstrap-fb-test"),
                None,
            )
            .unwrap();

        let now_ms = now_unix_ms() as i64;
        let dead_key = tofu_resource_fabric::supply::SupplyHealthLedger::credential_supply_id(
            "prov-dead",
            "cred-dead",
            "",
        );
        crate::engine::tools::resource_brief::record_supply_quota_exhausted(
            &client,
            owner,
            &dead_key,
            "insufficient_quota",
            Some(now_ms + 3_600_000),
            now_ms,
        );

        let make_ctx = || {
            let web_config = WebToolConfig::default();
            let oauth_transport = Arc::new(RustlsOAuthRefreshTransport {
                web_config: web_config.clone(),
            });
            let oauth_manager = OAuthTokenManager::new(
                Arc::new(Arc::clone(&client)),
                oauth_transport,
                SecretKeySource::ConfigDir(root_path.join("config")),
            );
            ServeContext {
                client: Arc::clone(&client),
                owner_user_id: owner,
                data_root: root_path.clone(),
                provider_base_url: None,
                storage_capabilities: Arc::new(StorageCapabilityAuthority::fixed(
                    tofu_storage_client::StorageBackend::Sqlite.capabilities(),
                    json!({"ready": true}),
                )),
                trading_replay: None,
                worker_id: "bootstrap-test-worker".into(),
                registry: ActiveTurnRegistry::new(),
                swarms: super::super::super::resident::SwarmSessionRegistry::new(),
                human_gates: PendingHumanGateRegistry::new(),
                transport: Arc::new(HttpStreamingTransport::new().unwrap()),
                circuit_breaker: ProviderCircuitBreaker::new(3, Duration::from_secs(30)),
                oauth_manager,
                redactor: Arc::new(crate::engine::redaction::ExactValueRedactor::new(
                    std::iter::empty::<(&str, &str)>(),
                )),
                mcp_client: None,
                web_config,
                domain_cli: DomainCliPool::new(),
                browser: tofu_browser::bridge::BrowserBridge::new(root_path.join("config")),
                scratch: None,
                #[cfg(target_os = "linux")]
                skill_transfer_scratch: std::sync::OnceLock::new(),
                compaction_pool: std::sync::OnceLock::new(),
                auto_resume_pause_guard: None,
                wake_hook: None,
                channel_outbox_wake: None,
                shutdown: Arc::new(AtomicBool::new(false)),
                shutdown_cancel: CancelToken::new(),
            }
        };

        let attempt_cfg = Map::new();
        // 1. Completely exhausted explicit fallback is filtered out on a cold circuit breaker
        //    and does not shrink context.window to the excluded fallback's 16k window.
        let ctx_dead = make_ctx();
        let (provider_dead, route_ctx_dead) = build_provider_with_routing_store(
            &ctx_dead,
            &attempt_cfg,
            "model-primary",
            Some("model-fallback-dead"),
            "conv-dead",
            "att-dead",
            None,
        )
        .expect("build provider");
        assert!(
            !route_ctx_dead
                .fallback_models
                .contains(&"model-fallback-dead".to_owned()),
            "exhausted explicit fallback leaked into fallback_models: {:?}",
            route_ctx_dead.fallback_models
        );
        assert!(!provider_dead.routes.contains_key("model-fallback-dead"));
        assert_eq!(route_ctx_dead.window, Some(128_000));

        // 2. Split explicit fallback drops the exhausted target while retaining the healthy target.
        let ctx_split = make_ctx();
        let (provider_split, route_ctx_split) = build_provider_with_routing_store(
            &ctx_split,
            &attempt_cfg,
            "model-primary",
            Some("model-fallback-split"),
            "conv-split",
            "att-split",
            None,
        )
        .expect("build provider split");
        assert_eq!(
            route_ctx_split.fallback_models.first().map(String::as_str),
            Some("model-fallback-split")
        );
        // Explicit fallback stays lazy at startup (zero secret/OAuth work until failover)
        // and filters out the exhausted credential when resolved on demand.
        assert!(
            !provider_split.routes.contains_key("model-fallback-split"),
            "explicit fallback must stay lazy instead of eager in routes"
        );
        let split_targets = provider_split
            .lazy_fallback_routes
            .as_ref()
            .expect("lazy fallback resolver")
            .resolve_targets("model-fallback-split")
            .expect("on-demand fallback targets");
        let split_creds: Vec<&str> = split_targets
            .iter()
            .map(|t| t.credential_id.as_str())
            .collect();
        assert_eq!(split_creds, vec!["cred-healthy"]);
        // Primary's 128K window is preserved at startup (no premature clamping
        // to fallback's smaller 64K window); fallback's exact 64K window is
        // tracked in `model_context_windows` for dynamic post-failover sizing.
        assert_eq!(route_ctx_split.window, Some(128_000));
        assert_eq!(
            route_ctx_split
                .model_context_windows
                .get("model-fallback-split")
                .copied(),
            Some(64_000)
        );

        drop(ctx_dead);
        drop(ctx_split);
        drop(client);
        drop(lease);
        let _ = worker.join();
        let _ = std::fs::remove_dir_all(&root_path);
    }

    #[cfg(unix)]
    #[test]
    fn build_provider_scopes_circuit_breaker_state_per_owner() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixStream;
        use tofu_db::daemon::{serve_supervised, DaemonConfig};
        use tofu_db::engine::Engine;
        use tofu_storage_client::{ClientConfig, KnownCredentialRedactor};

        const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
        let owner_a = 11u64;
        let owner_b = 22u64;
        let root_path = std::env::temp_dir().join(format!(
            "tofu-bootstrap-owner-cb-test-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        std::fs::create_dir_all(root_path.join("config")).unwrap();
        let db_dir = root_path.join("tofudb");
        drop(Engine::initialize(&db_dir).unwrap());
        let config = DaemonConfig::new(&db_dir, owner_a, Some(1), &mut SECRET.to_vec()).unwrap();
        let (lease, reader) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        let port = readiness["port"].as_u64().unwrap() as u16;
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                port,
                SECRET,
                owner_a,
                Some(1),
            ))
            .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));

        let doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [{"creator_id": "local", "name": "Local"}],
            "models": [
                {"creator_id": "local", "model_id": "model-primary", "display_name": "Primary", "capabilities": ["text"], "context_window": 128000, "quality_rank": 1.0, "registration_state": "ready"},
                {"creator_id": "local", "model_id": "model-fb-other", "display_name": "FB Other", "capabilities": ["text"], "context_window": 64000, "quality_rank": 2.0, "registration_state": "ready"},
                {"creator_id": "local", "model_id": "model-fb-self", "display_name": "FB Self", "capabilities": ["text"], "context_window": 32000, "quality_rank": 3.0, "registration_state": "ready"}
            ],
            "providers": [
                {"provider_id": "prov-primary", "name": "Primary", "scope": "local"},
                {"provider_id": "prov-other", "name": "Other", "scope": "local"},
                {"provider_id": "prov-self", "name": "Self", "scope": "local"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-p", "provider_id": "prov-primary", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa-o", "provider_id": "prov-other", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa-s", "provider_id": "prov-self", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c-p", "provider_access_id": "pa-p", "base_url": "http://127.0.0.1:18101/v1", "protocol": "local_serve", "enabled": true, "priority": 1, "extra_headers": {}},
                {"connection_id": "c-o", "provider_access_id": "pa-o", "base_url": "http://127.0.0.1:18102/v1", "protocol": "local_serve", "enabled": true, "priority": 1, "extra_headers": {}},
                {"connection_id": "c-s", "provider_access_id": "pa-s", "base_url": "http://127.0.0.1:18103/v1", "protocol": "local_serve", "enabled": true, "priority": 1, "extra_headers": {}}
            ],
            "credentials": [
                {"credential_id": "cred-p", "provider_access_id": "pa-p", "kind": "local_identity", "secret_reference": "", "enabled": true, "authorization": {"connection_ids": ["c-p"], "models": [{"creator_id": "local", "model_id": "model-primary"}]}, "quota_policy": {}},
                {"credential_id": "cred-other", "provider_access_id": "pa-o", "kind": "local_identity", "secret_reference": "", "enabled": true, "authorization": {"connection_ids": ["c-o"], "models": [{"creator_id": "local", "model_id": "model-fb-other"}]}, "quota_policy": {}},
                {"credential_id": "cred-self", "provider_access_id": "pa-s", "kind": "local_identity", "secret_reference": "", "enabled": true, "authorization": {"connection_ids": ["c-s"], "models": [{"creator_id": "local", "model_id": "model-fb-self"}]}, "quota_policy": {}}
            ],
            "offerings": [
                {"offering_id": "o-p", "provider_access_id": "pa-p", "identity_state": "confirmed", "model": {"creator_id": "local", "model_id": "model-primary"}, "enabled": true, "stale": false, "capabilities": ["text"], "context_window": 128000, "priority": 1, "actual_pricing": {"currency": "USD", "unit": "per_million_tokens", "input": 0, "output": 0, "cache_read": 0, "cache_write": 0}},
                {"offering_id": "o-o", "provider_access_id": "pa-o", "identity_state": "confirmed", "model": {"creator_id": "local", "model_id": "model-fb-other"}, "enabled": true, "stale": false, "capabilities": ["text"], "context_window": 64000, "priority": 1, "actual_pricing": {"currency": "USD", "unit": "per_million_tokens", "input": 0, "output": 0, "cache_read": 0, "cache_write": 0}},
                {"offering_id": "o-s", "provider_access_id": "pa-s", "identity_state": "confirmed", "model": {"creator_id": "local", "model_id": "model-fb-self"}, "enabled": true, "stale": false, "capabilities": ["text"], "context_window": 32000, "priority": 1, "actual_pricing": {"currency": "USD", "unit": "per_million_tokens", "input": 0, "output": 0, "cache_read": 0, "cache_write": 0}}
            ],
            "deployments": [
                {"deployment_id": "d-p", "offering_id": "o-p", "connection_id": "c-p", "wire_model_id": "model-primary", "priority": 1, "max_output_tokens": 1024, "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-o", "offering_id": "o-o", "connection_id": "c-o", "wire_model_id": "model-fb-other", "priority": 1, "max_output_tokens": 1024, "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-s", "offering_id": "o-s", "connection_id": "c-s", "wire_model_id": "model-fb-self", "priority": 1, "max_output_tokens": 1024, "identity_confidence": "high", "probe_status": "passed"}
            ],
            "revocation_history": []
        });
        client
            .command(
                "model_routing.commit",
                json!({
                    "owner_user_id": owner_a,
                    "tenant_id": "",
                    "expected_revision": 0,
                    "document": doc,
                    "updated_at": 10.0,
                })
                .as_object(),
                Some("commit-bootstrap-owner-cb-test"),
                None,
            )
            .unwrap();

        let now_ms = now_unix_ms() as i64;
        let ledger_key = tofu_resource_fabric::supply::SupplyHealthLedger::credential_supply_id(
            "prov-ledger",
            "cred-ledger",
            "",
        );
        crate::engine::tools::resource_brief::record_supply_quota_exhausted(
            &client,
            owner_a,
            &ledger_key,
            "durable_exhaustion",
            Some(now_ms + 3_600_000),
            now_ms,
        );

        let shared_cb = ProviderCircuitBreaker::new(3, Duration::from_secs(30));
        let reset_ms = (now_ms as u64) + 3_600_000;
        let other_target = WireEndpointTarget {
            provider_id: "prov-other".into(),
            credential_id: "cred-other".into(),
            ..WireEndpointTarget::default()
        };
        let self_target = WireEndpointTarget {
            provider_id: "prov-self".into(),
            credential_id: "cred-self".into(),
            ..WireEndpointTarget::default()
        };
        // Trip `cred-other` for owner_b (and legacy owner 0); must NOT trip owner_a.
        shared_cb.record_quota_exhausted(owner_b, &other_target, Some(reset_ms), "other", None);
        shared_cb.record_quota_exhausted(0, &other_target, Some(reset_ms), "legacy", None);
        // Trip `cred-self` for owner_a in memory only; MUST filter out for owner_a.
        shared_cb.record_quota_exhausted(owner_a, &self_target, Some(reset_ms), "self", None);

        let web_config = WebToolConfig::default();
        let oauth_transport = Arc::new(RustlsOAuthRefreshTransport {
            web_config: web_config.clone(),
        });
        let oauth_manager = OAuthTokenManager::new(
            Arc::new(Arc::clone(&client)),
            oauth_transport,
            SecretKeySource::ConfigDir(root_path.join("config")),
        );
        let ctx_a = ServeContext {
            client: Arc::clone(&client),
            owner_user_id: owner_a,
            data_root: root_path.clone(),
            provider_base_url: None,
            storage_capabilities: Arc::new(StorageCapabilityAuthority::fixed(
                tofu_storage_client::StorageBackend::Sqlite.capabilities(),
                json!({"ready": true}),
            )),
            trading_replay: None,
            worker_id: "bootstrap-owner-cb-worker".into(),
            registry: ActiveTurnRegistry::new(),
            swarms: super::super::super::resident::SwarmSessionRegistry::new(),
            human_gates: PendingHumanGateRegistry::new(),
            transport: Arc::new(HttpStreamingTransport::new().unwrap()),
            circuit_breaker: Arc::clone(&shared_cb),
            oauth_manager,
            redactor: Arc::new(crate::engine::redaction::ExactValueRedactor::new(
                std::iter::empty::<(&str, &str)>(),
            )),
            mcp_client: None,
            web_config,
            domain_cli: DomainCliPool::new(),
            browser: tofu_browser::bridge::BrowserBridge::new(root_path.join("config")),
            scratch: None,
            #[cfg(target_os = "linux")]
            skill_transfer_scratch: std::sync::OnceLock::new(),
            compaction_pool: std::sync::OnceLock::new(),
            auto_resume_pause_guard: None,
            wake_hook: None,
            channel_outbox_wake: None,
            shutdown: Arc::new(AtomicBool::new(false)),
            shutdown_cancel: CancelToken::new(),
        };

        let attempt_cfg = Map::new();
        let (provider_other, route_ctx_other) = build_provider_with_routing_store(
            &ctx_a,
            &attempt_cfg,
            "model-primary",
            Some("model-fb-other"),
            "conv-owner-a-1",
            "att-owner-a-1",
            None,
        )
        .expect("build provider for owner_a with owner_b-tripped fallback");
        assert!(
            route_ctx_other
                .fallback_models
                .contains(&"model-fb-other".to_owned()),
            "owner_b/owner_0 trip leaked into owner_a fallback_models: {:?}",
            route_ctx_other.fallback_models
        );
        assert!(
            !provider_other.routes.contains_key("model-fb-other"),
            "explicit fallback must stay lazy until failover"
        );
        assert_eq!(
            provider_other.healthy_providers_for_model("model-fb-other"),
            vec!["prov-other".to_owned()]
        );
        assert!(
            !route_ctx_other
                .fallback_models
                .contains(&"model-fb-self".to_owned()),
            "owner_a-tripped automatic fallback leaked into fallback_models: {:?}",
            route_ctx_other.fallback_models
        );

        let (provider_self, route_ctx_self) = build_provider_with_routing_store(
            &ctx_a,
            &attempt_cfg,
            "model-primary",
            Some("model-fb-self"),
            "conv-owner-a-2",
            "att-owner-a-2",
            None,
        )
        .expect("build provider for owner_a with owner_a-tripped explicit fallback");
        assert!(
            !route_ctx_self
                .fallback_models
                .contains(&"model-fb-self".to_owned()),
            "owner_a-tripped explicit fallback leaked: {:?}",
            route_ctx_self.fallback_models
        );
        assert!(!provider_self.routes.contains_key("model-fb-self"));
        // Auto-compiled catalog fallback `model-fb-other` must be registered
        // lazily (NOT eagerly materialized into `provider_self.routes`) while
        // still advertising healthy alternate availability and resolving on
        // demand when `healthy_providers_for_model` probes it.
        assert!(
            route_ctx_self
                .fallback_models
                .contains(&"model-fb-other".to_owned()),
            "catalog fallback model-fb-other missing from lazy fallback_models: {:?}",
            route_ctx_self.fallback_models
        );
        assert!(
            !provider_self.routes.contains_key("model-fb-other"),
            "auto-compiled catalog fallback must stay lazy instead of eager in routes"
        );
        assert!(provider_self.has_healthy_alternate_model("model-primary"));
        assert_eq!(
            provider_self.healthy_providers_for_model("model-fb-other"),
            vec!["prov-other".to_owned()]
        );

        // Durable ledger hydration must populate owner_a only (not owner_b or owner 0).
        let cooldowns_a = shared_cb.active_credential_cooldowns_for_owner(owner_a);
        let cooldowns_b = shared_cb.active_credential_cooldowns_for_owner(owner_b);
        let cooldowns_0 = shared_cb.active_credential_cooldowns_for_owner(0);
        assert!(
            cooldowns_a.iter().any(|(k, ..)| k == &ledger_key),
            "expected {ledger_key} hydrated under owner_a, got {cooldowns_a:?}"
        );
        assert!(
            !cooldowns_b.iter().any(|(k, ..)| k == &ledger_key),
            "{ledger_key} leaked into owner_b: {cooldowns_b:?}"
        );
        assert!(
            !cooldowns_0.iter().any(|(k, ..)| k == &ledger_key),
            "{ledger_key} leaked into legacy owner 0: {cooldowns_0:?}"
        );

        drop(ctx_a);
        drop(client);
        drop(lease);
        let _ = worker.join();
        let _ = std::fs::remove_dir_all(&root_path);
    }
}

#[cfg(all(test, unix))]
pub(in crate::engine::serve) mod mock_storage_tests {
    use super::*;
    use std::io::BufReader;
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::AtomicUsize;
    use tofu_db::protocol::{read_frame, write_frame, Message, Response};
    use tofu_storage_client::{ClientConfig, KnownCredentialRedactor};

    const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
    const OWNER: u64 = 7;

    #[derive(Debug, Clone)]
    pub(in crate::engine::serve) struct RecordedRequest {
        pub(in crate::engine::serve) operation: String,
        pub(in crate::engine::serve) command_id: Option<String>,
        pub(in crate::engine::serve) payload: Value,
    }

    pub(in crate::engine::serve) enum MockReply {
        Ok(Value),
        Err(&'static str, &'static str),
    }

    pub(in crate::engine::serve) struct MockStorage {
        ctx: Option<ServeContext>,
        recorded: Arc<Mutex<Vec<RecordedRequest>>>,
        stop: Arc<AtomicBool>,
        port: u16,
        root: PathBuf,
        handle: Option<JoinHandle<()>>,
    }

    impl MockStorage {
        pub(in crate::engine::serve) fn start<F>(tag: &str, handler: F) -> Self
        where
            F: Fn(&RecordedRequest, usize) -> MockReply + Send + Sync + 'static,
        {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let root = std::env::temp_dir().join(format!(
                "tofu-restart-reconcile-{tag}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::create_dir_all(root.join("config"));
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock storage");
            let port = listener.local_addr().expect("mock addr").port();
            let recorded = Arc::new(Mutex::new(Vec::<RecordedRequest>::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let recorded_srv = Arc::clone(&recorded);
            let stop_srv = Arc::clone(&stop);
            let handler = Arc::new(handler);
            let handle = std::thread::spawn(move || {
                let mut conn_handles = Vec::new();
                while !stop_srv.load(Ordering::SeqCst) {
                    let Ok((mut writer, _)) = listener.accept() else {
                        break;
                    };
                    if stop_srv.load(Ordering::SeqCst) {
                        break;
                    }
                    let recorded_conn = Arc::clone(&recorded_srv);
                    let handler_conn = Arc::clone(&handler);
                    conn_handles.push(std::thread::spawn(move || {
                        let Ok(cloned) = writer.try_clone() else {
                            return;
                        };
                        let mut reader = BufReader::new(cloned);
                        let Ok(Message::Hello(hello)) = read_frame(&mut reader) else {
                            return;
                        };
                        let hello_resp = Message::Response(Response {
                            correlation_id: hello.correlation_id,
                            schema_id: hello.schema_ids[0],
                            payload: Vec::new(),
                            status: 0,
                            error_code: None,
                            error_message: None,
                            retryable: false,
                        });
                        if write_frame(&mut writer, &hello_resp).is_err() {
                            return;
                        }
                        while let Ok(Message::Request(req)) = read_frame(&mut reader) {
                            let payload: Value =
                                serde_json::from_slice(&req.payload).unwrap_or(Value::Null);
                            let entry = RecordedRequest {
                                operation: req.operation,
                                command_id: req.command_id,
                                payload,
                            };
                            let op_index = {
                                let mut guard = recorded_conn
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                let count = guard
                                    .iter()
                                    .filter(|r| r.operation == entry.operation)
                                    .count();
                                guard.push(entry.clone());
                                count
                            };
                            let resp = match handler_conn(&entry, op_index) {
                                MockReply::Ok(value) => Response {
                                    correlation_id: req.correlation_id,
                                    schema_id: req.schema_id,
                                    payload: serde_json::to_vec(&value).unwrap_or_default(),
                                    status: 0,
                                    error_code: None,
                                    error_message: None,
                                    retryable: false,
                                },
                                MockReply::Err(code, message) => Response {
                                    correlation_id: req.correlation_id,
                                    schema_id: req.schema_id,
                                    payload: Vec::new(),
                                    status: 1,
                                    error_code: Some(code.to_owned()),
                                    error_message: Some(message.to_owned()),
                                    retryable: false,
                                },
                            };
                            if write_frame(&mut writer, &Message::Response(resp)).is_err() {
                                break;
                            }
                        }
                    }));
                }
                for conn in conn_handles {
                    let _ = conn.join();
                }
            });
            let client = Arc::new(
                StorageV2Client::new(ClientConfig::new("127.0.0.1", port, SECRET, OWNER, Some(1)))
                    .expect("build storage client"),
            );
            client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
            let ctx = super::execute_job::settlement_and_queue_tests::test_serve_context(
                client,
                root.clone(),
                OWNER,
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicUsize::new(0)),
            );
            Self {
                ctx: Some(ctx),
                recorded,
                stop,
                port,
                root,
                handle: Some(handle),
            }
        }

        pub(in crate::engine::serve) fn ctx(&self) -> &ServeContext {
            self.ctx.as_ref().expect("mock ctx alive")
        }

        pub(in crate::engine::serve) fn enable_owner_scoped_capability(&mut self, field: &str) {
            let ctx = self.ctx.as_mut().expect("mock ctx alive");
            let mut health = json!({"ready": true});
            health[field] = json!(1);
            ctx.storage_capabilities = Arc::new(
                super::super::storage_capabilities::StorageCapabilityAuthority::fixed(
                    tofu_storage_client::StorageBackend::Sqlite.capabilities(),
                    health,
                ),
            );
        }

        pub(in crate::engine::serve) fn calls(&self, operation: &str) -> Vec<RecordedRequest> {
            self.recorded
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .filter(|r| r.operation == operation)
                .cloned()
                .collect()
        }
    }

    impl Drop for MockStorage {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            drop(self.ctx.take());
            let _ = TcpStream::connect(("127.0.0.1", self.port));
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn interrupted_turn(
        current_attempt_id: &str,
        revision: u64,
        content: &str,
        resume_ops: &[&str],
    ) -> Value {
        let options: Vec<Value> = resume_ops
            .iter()
            .map(|op| json!({"operation": op, "anchor": {}}))
            .collect();
        json!({
            "turnId": "turn-1",
            "conversationId": "conv-1",
            "status": "interrupted",
            "currentAttemptId": current_attempt_id,
            "projectionRevision": revision,
            "projection": {
                "content": content,
                "thinking": "",
                "toolRounds": [],
            },
            "settlement": {
                "outcome": "interrupted",
                "cause": "server_restart",
                "usage": {"rounds": if content.is_empty() { 0 } else { 1 }, "totalTokens": if content.is_empty() { 0 } else { 42 }},
                "resumeOptions": options,
            },
        })
    }

    fn default_checkpoint_miss(op: &str) -> MockReply {
        match op {
            "compaction_archive.get" => MockReply::Ok(json!({"archive": null})),
            "compaction_archive.list" => MockReply::Ok(json!([])),
            other => panic!("unexpected storage operation: {other}"),
        }
    }

    fn default_checkpoint_hit(op: &str) -> MockReply {
        match op {
            "compaction_archive.get" => MockReply::Ok(json!({
                "archive": {"resultStatus": "completed"},
            })),
            "compaction_archive.list" => MockReply::Ok(json!({"archives": []})),
            other => panic!("unexpected storage operation: {other}"),
        }
    }

    /// A completed-checkpoint list row in the exact envelope both storage
    /// authorities return from `compaction_archive.list`: the metadata map
    /// itself (no nested `receipt` object). The locator's fallback scan reads
    /// its identity from the top-level `id`/`taskId` and checkpoint markers
    /// from `trigger` / `resultStatus`.
    fn completed_checkpoint_list_row(archive_id: &str) -> Value {
        json!({
            "schemaVersion": "tofu.compaction-archive/v3",
            "id": archive_id,
            "convId": "conv-1",
            "trigger": "checkpoint",
            "taskId": "conversation-attempt:att-1",
            "resultStatus": "completed",
            "hasReceipt": true,
        })
    }

    #[test]
    fn locate_fallback_scan_reads_completed_checkpoint_list_envelope() {
        let mock = MockStorage::start("locate-scan", |req, _idx| match req.operation.as_str() {
            "compaction_archive.get" => MockReply::Ok(json!({"archive": null})),
            "compaction_archive.list" => MockReply::Ok(json!({
                "archives": [completed_checkpoint_list_row("ckpt-att-1")],
            })),
            other => panic!("unexpected storage operation: {other}"),
        });
        let found = locate_source_checkpoint_archive(
            &mock.ctx().client,
            OWNER,
            "conv-1",
            "turn-1",
            "att-1",
            &Map::new(),
        );
        assert_eq!(found.as_deref(), Some("ckpt-att-1"));
    }

    #[test]
    fn locate_scan_ignores_non_completed_checkpoint_rows() {
        let mock = MockStorage::start("locate-scan-pending", |req, _idx| {
            match req.operation.as_str() {
                "compaction_archive.get" => MockReply::Ok(json!({"archive": null})),
                "compaction_archive.list" => MockReply::Ok(json!({
                    "archives": [{
                        "schemaVersion": "tofu.compaction-archive/v3",
                        "id": "ckpt-att-1",
                        "convId": "conv-1",
                        "trigger": "checkpoint",
                        "taskId": "conversation-attempt:att-1",
                        "resultStatus": "pending",
                        "hasReceipt": true,
                    }],
                })),
                other => panic!("unexpected storage operation: {other}"),
            }
        });
        let found = locate_source_checkpoint_archive(
            &mock.ctx().client,
            OWNER,
            "conv-1",
            "turn-1",
            "att-1",
            &Map::new(),
        );
        assert_eq!(found, None);
    }

    #[test]
    fn locate_rejects_stale_grandparent_explicit_checkpoint_id() {
        let mock = MockStorage::start("locate-stale-explicit", |req, _idx| {
            match req.operation.as_str() {
                "compaction_archive.get" => match req.payload["archive_id"].as_str() {
                    Some("ckpt-att-grandparent") => MockReply::Ok(json!({
                        "archive": {
                            "resultStatus": "completed",
                            "receipt": {
                                "turnId": "turn-1",
                                "attemptId": "att-grandparent",
                                "trigger": "checkpoint",
                            },
                        },
                    })),
                    _ => MockReply::Ok(json!({"archive": null})),
                },
                "compaction_archive.list" => MockReply::Ok(json!({"archives": []})),
                other => panic!("unexpected storage operation: {other}"),
            }
        });
        let mut cfg = Map::new();
        cfg.insert("_checkpointArchiveId".into(), json!("ckpt-att-grandparent"));
        let found = locate_source_checkpoint_archive(
            &mock.ctx().client,
            OWNER,
            "conv-1",
            "turn-1",
            "att-1",
            &cfg,
        );
        assert_eq!(
            found, None,
            "inherited grandparent archive ID must not fabricate a checkpoint for att-1"
        );
    }

    #[test]
    fn produced_source_without_checkpoint_selects_regenerate_not_continue() {
        let turn = interrupted_turn("att-1", 3, "partial answer", &["continue", "regenerate"]);
        assert_eq!(
            select_restart_resume_operation(&turn, false),
            Some("regenerate")
        );
        assert_eq!(
            select_restart_resume_operation(&turn, true),
            Some("continue")
        );
    }

    #[test]
    fn mid_prose_restart_with_checkpoint_selects_checkpoint_resume_and_dispatches() {
        let turn = interrupted_turn(
            "att-1",
            3,
            "partial summary prose",
            &["checkpoint_resume", "regenerate"],
        );
        assert_eq!(
            select_restart_resume_operation(&turn, true),
            Some("checkpoint_resume")
        );
        assert_eq!(
            select_restart_resume_operation(&turn, false),
            Some("regenerate")
        );

        let mock = MockStorage::start("mid-prose-checkpoint-resume", |req, _idx| {
            match req.operation.as_str() {
                "turn.get" => MockReply::Ok(interrupted_turn(
                    "att-1",
                    3,
                    "partial summary prose",
                    &["checkpoint_resume", "regenerate"],
                )),
                "turn.attempt.create" => MockReply::Ok(json!({
                    "attempt": {"attemptId": "att-2", "status": "pending", "taskId": ""},
                })),
                "turn.attempt.dispatch_worker" => MockReply::Ok(json!({
                    "created": true,
                    "attempt": {"attemptId": "att-2", "status": "pending", "taskId": "conversation-attempt:att-2"},
                    "job": {"taskId": "conversation-attempt:att-2"},
                })),
                other => default_checkpoint_hit(other),
            }
        });
        let got = try_dispatch_restart_successor(
            mock.ctx(),
            "conv-1",
            "turn-1",
            "att-1",
            Some(3),
            &Map::new(),
        );
        assert_eq!(got.as_deref(), Some("att-2"));
        let creates = mock.calls("turn.attempt.create");
        assert_eq!(creates.len(), 1);
        assert_eq!(creates[0].payload["operation"], "checkpoint_resume");
        assert_eq!(mock.calls("turn.attempt.dispatch_worker").len(), 1);
    }

    #[test]
    fn unproduced_restart_without_checkpoint_regenerates_even_without_advertised_option() {
        let mock = MockStorage::start("unproduced-regen", |req, _idx| {
            match req.operation.as_str() {
                "turn.get" => MockReply::Ok(interrupted_turn("att-1", 3, "", &["continue"])),
                "turn.attempt.create" => MockReply::Ok(json!({
                    "attempt": {"attemptId": "att-2", "status": "pending", "taskId": ""},
                })),
                "turn.attempt.dispatch_worker" => MockReply::Ok(json!({
                    "created": true,
                    "attempt": {"attemptId": "att-2", "status": "pending", "taskId": "conversation-attempt:att-2"},
                    "job": {"taskId": "conversation-attempt:att-2"},
                })),
                other => default_checkpoint_miss(other),
            }
        });
        let got = try_dispatch_restart_successor(
            mock.ctx(),
            "conv-1",
            "turn-1",
            "att-1",
            Some(3),
            &Map::new(),
        );
        assert_eq!(got.as_deref(), Some("att-2"));
        let creates = mock.calls("turn.attempt.create");
        assert_eq!(creates.len(), 1);
        assert_eq!(creates[0].payload["operation"], "regenerate");
        assert_eq!(mock.calls("turn.attempt.dispatch_worker").len(), 1);
    }

    #[test]
    fn legacy_produced_continue_only_without_checkpoint_stands_down() {
        let mut turn = interrupted_turn("att-1", 3, "", &["continue"]);
        turn["projection"]["usage"] = json!({"rounds": 1, "totalTokens": 42});
        assert_eq!(
            select_restart_resume_operation(&turn, false),
            None,
            "without a checkpoint or advertised regenerate, never dispatch doomed continue"
        );
        assert_eq!(
            select_restart_resume_operation(&turn, true),
            Some("continue")
        );
    }

    #[test]
    fn answer_guidance_never_regenerates_even_without_checkpoint() {
        let turn = interrupted_turn("att-1", 3, "", &["answer_guidance", "regenerate"]);
        assert_eq!(select_restart_resume_operation(&turn, false), None);
        assert_eq!(select_restart_resume_operation(&turn, true), None);
    }

    #[test]
    fn case_a1_conflict_dispatches_existing_unbound_pending_successor() {
        let mock = MockStorage::start("a1", |req, idx| match req.operation.as_str() {
            "turn.get" if idx == 0 => {
                MockReply::Ok(interrupted_turn("att-1", 3, "partial", &["continue"]))
            }
            "turn.get" => MockReply::Ok(json!({
                "turnId": "turn-1",
                "status": "pending",
                "currentAttemptId": "att-2",
                "projectionRevision": 4,
                "settlement": {},
            })),
            "turn.attempt.create" => {
                MockReply::Err("database_conflict", "this turn already has a live attempt")
            }
            "turn.attempt.get" => MockReply::Ok(json!({
                "attemptId": "att-2",
                "status": "pending",
                "taskId": "",
            })),
            "turn.attempt.dispatch_worker" => MockReply::Ok(json!({
                "created": true,
                "attempt": {"attemptId": "att-2", "status": "pending", "taskId": "conversation-attempt:att-2"},
                "job": {"taskId": "conversation-attempt:att-2"},
            })),
            other => default_checkpoint_hit(other),
        });

        let got = try_dispatch_restart_successor(
            mock.ctx(),
            "conv-1",
            "turn-1",
            "att-1",
            Some(3),
            &Map::new(),
        );
        assert_eq!(got.as_deref(), Some("att-2"));
        assert_eq!(mock.calls("turn.attempt.create").len(), 1);
        let dispatches = mock.calls("turn.attempt.dispatch_worker");
        assert_eq!(dispatches.len(), 1);
        assert_eq!(dispatches[0].payload["attempt_id"], "att-2");
        assert_eq!(
            dispatches[0].command_id.as_deref(),
            Some("restart-resume:att-1:dispatch")
        );
    }

    #[test]
    fn case_a2_conflict_adopts_running_or_bound_successor_without_double_dispatch() {
        for (tag, status, task_id) in [
            ("a2-run", "running", "conversation-attempt:att-2"),
            ("a2-bound", "pending", "conversation-attempt:att-2"),
        ] {
            let mock = MockStorage::start(tag, move |req, idx| match req.operation.as_str() {
                "turn.get" if idx == 0 => {
                    MockReply::Ok(interrupted_turn("att-1", 3, "partial", &["continue"]))
                }
                "turn.get" => MockReply::Ok(json!({
                    "turnId": "turn-1",
                    "status": status,
                    "currentAttemptId": "att-2",
                    "projectionRevision": 4,
                    "settlement": {},
                })),
                "turn.attempt.create" => {
                    MockReply::Err("database_conflict", "this turn already has a live attempt")
                }
                "turn.attempt.get" => MockReply::Ok(json!({
                    "attemptId": "att-2",
                    "status": status,
                    "taskId": task_id,
                })),
                other => default_checkpoint_hit(other),
            });

            let got = try_dispatch_restart_successor(
                mock.ctx(),
                "conv-1",
                "turn-1",
                "att-1",
                Some(3),
                &Map::new(),
            );
            assert_eq!(got.as_deref(), Some("att-2"), "case {tag}");
            assert_eq!(mock.calls("turn.attempt.create").len(), 1, "case {tag}");
            assert!(
                mock.calls("turn.attempt.dispatch_worker").is_empty(),
                "case {tag} must not double-dispatch"
            );
        }
    }

    #[test]
    fn case_a3_conflict_with_terminal_existing_successor_does_not_dispatch() {
        for (tag, status, expected) in [
            ("a3-done", "completed", Some("att-2")),
            ("a3-fail", "failed", None),
            ("a3-cancel", "cancelled", None),
        ] {
            let mock = MockStorage::start(tag, move |req, idx| match req.operation.as_str() {
                "turn.get" if idx == 0 => {
                    MockReply::Ok(interrupted_turn("att-1", 3, "partial", &["continue"]))
                }
                "turn.get" => MockReply::Ok(json!({
                    "turnId": "turn-1",
                    "status": status,
                    "currentAttemptId": "att-2",
                    "projectionRevision": 5,
                    "settlement": {"outcome": status, "resumeOptions": []},
                })),
                "turn.attempt.create" => {
                    MockReply::Err("turn_projection_stale", "The turn changed")
                }
                "turn.attempt.get" => MockReply::Ok(json!({
                    "attemptId": "att-2",
                    "status": status,
                    "taskId": "conversation-attempt:att-2",
                })),
                other => default_checkpoint_hit(other),
            });

            let got = try_dispatch_restart_successor(
                mock.ctx(),
                "conv-1",
                "turn-1",
                "att-1",
                Some(3),
                &Map::new(),
            );
            assert_eq!(got.as_deref(), expected, "case {tag}");
            assert!(
                mock.calls("turn.attempt.dispatch_worker").is_empty(),
                "case {tag} must not dispatch terminal attempt"
            );
        }
    }

    #[test]
    fn case_b1_projection_stale_advancing_revision_reissues_with_distinct_command_id() {
        let mock = MockStorage::start("b1", |req, idx| match req.operation.as_str() {
            "turn.get" if idx == 0 => {
                MockReply::Ok(interrupted_turn("att-1", 3, "partial", &["continue"]))
            }
            "turn.get" => MockReply::Ok(interrupted_turn("att-1", 4, "partial", &["continue"])),
            "turn.attempt.create" if idx == 0 => {
                MockReply::Err("turn_projection_stale", "The turn changed")
            }
            "turn.attempt.create" => MockReply::Ok(json!({
                "attempt": {"attemptId": "att-2", "status": "pending", "taskId": ""},
            })),
            "turn.attempt.dispatch_worker" => MockReply::Ok(json!({
                "created": true,
                "attempt": {"attemptId": "att-2", "status": "pending", "taskId": "conversation-attempt:att-2"},
                "job": {"taskId": "conversation-attempt:att-2"},
            })),
            other => default_checkpoint_hit(other),
        });

        let got = try_dispatch_restart_successor(
            mock.ctx(),
            "conv-1",
            "turn-1",
            "att-1",
            Some(3),
            &Map::new(),
        );
        assert_eq!(got.as_deref(), Some("att-2"));
        let creates = mock.calls("turn.attempt.create");
        assert_eq!(creates.len(), 2);
        assert_eq!(creates[0].payload["expected_projection_revision"], 3);
        assert_eq!(creates[1].payload["expected_projection_revision"], 4);
        assert_eq!(creates[1].payload["operation"], "continue");
        assert_eq!(
            creates[0].command_id.as_deref(),
            Some("restart-resume:att-1")
        );
        let second_cmd = creates[1]
            .command_id
            .as_deref()
            .expect("reissue command_id");
        assert_ne!(second_cmd, "restart-resume:att-1");
        assert!(second_cmd.starts_with("restart-resume:"));
        assert_eq!(creates[1].payload["command_id"], second_cmd);
        assert!(
            second_cmd.len() + ":dispatch".len() <= tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES
        );
        let dispatches = mock.calls("turn.attempt.dispatch_worker");
        assert_eq!(dispatches.len(), 1);
        assert_eq!(dispatches[0].payload["attempt_id"], "att-2");
    }

    #[test]
    fn case_b2_later_turns_unacknowledged_regenerate_only_stands_down() {
        let mock = MockStorage::start("b2", |req, idx| match req.operation.as_str() {
            "turn.get" if idx == 0 => {
                MockReply::Ok(interrupted_turn("att-1", 3, "", &["regenerate"]))
            }
            "turn.get" => MockReply::Ok(interrupted_turn("att-1", 4, "", &["regenerate"])),
            "turn.attempt.create" => MockReply::Err(
                "turn_later_turns_unacknowledged",
                "Later Turns would be discarded; acknowledge exactly which ones.",
            ),
            other => default_checkpoint_miss(other),
        });

        let got = try_dispatch_restart_successor(
            mock.ctx(),
            "conv-1",
            "turn-1",
            "att-1",
            Some(3),
            &Map::new(),
        );
        assert_eq!(got, None);
        let creates = mock.calls("turn.attempt.create");
        assert_eq!(creates.len(), 1);
        assert_eq!(creates[0].payload["operation"], "regenerate");
        assert!(creates[0].payload.get("discard_later_turn_ids").is_none());
        assert!(mock.calls("turn.attempt.dispatch_worker").is_empty());
        assert_eq!(mock.calls("turn.get").len(), 2);
    }

    #[test]
    fn case_b2_later_turns_unacknowledged_continue_without_checkpoint_stands_down() {
        let mock = MockStorage::start("b2-no-ckpt", |req, _idx| match req.operation.as_str() {
            "turn.get" => MockReply::Ok(interrupted_turn(
                "att-1",
                3,
                "",
                &["continue", "regenerate"],
            )),
            "turn.attempt.create" => MockReply::Err(
                "turn_later_turns_unacknowledged",
                "Later Turns would be discarded; acknowledge exactly which ones.",
            ),
            other => default_checkpoint_miss(other),
        });

        let got = try_dispatch_restart_successor(
            mock.ctx(),
            "conv-1",
            "turn-1",
            "att-1",
            Some(3),
            &Map::new(),
        );
        assert_eq!(got, None);
        assert_eq!(mock.calls("turn.attempt.create").len(), 1);
        assert!(mock.calls("turn.attempt.dispatch_worker").is_empty());
    }

    #[test]
    fn case_b2_later_turns_unacknowledged_switches_to_continue_only_with_checkpoint() {
        let mock = MockStorage::start("b2-ckpt", |req, idx| match req.operation.as_str() {
            "turn.get" if idx == 0 => MockReply::Ok(interrupted_turn(
                "att-1",
                3,
                "",
                &["continue", "regenerate"],
            )),
            "turn.get" => MockReply::Ok(interrupted_turn(
                "att-1",
                3,
                "",
                &["continue", "regenerate"],
            )),
            "compaction_archive.get" if idx == 0 => MockReply::Ok(json!({"archive": null})),
            "compaction_archive.list" => MockReply::Ok(json!([])),
            "compaction_archive.get" => {
                MockReply::Ok(json!({"archive": {"resultStatus": "completed"}}))
            }
            "turn.attempt.create" if idx == 0 => MockReply::Err(
                "turn_later_turns_unacknowledged",
                "Later Turns would be discarded; acknowledge exactly which ones.",
            ),
            "turn.attempt.create" => MockReply::Ok(json!({
                "attempt": {"attemptId": "att-2", "status": "pending", "taskId": ""},
            })),
            "turn.attempt.dispatch_worker" => MockReply::Ok(json!({
                "created": true,
                "attempt": {"attemptId": "att-2", "status": "pending", "taskId": "conversation-attempt:att-2"},
            })),
            other => default_checkpoint_miss(other),
        });

        let got = try_dispatch_restart_successor(
            mock.ctx(),
            "conv-1",
            "turn-1",
            "att-1",
            Some(3),
            &Map::new(),
        );
        assert_eq!(got.as_deref(), Some("att-2"));
        let creates = mock.calls("turn.attempt.create");
        assert_eq!(creates.len(), 2);
        assert_eq!(creates[0].payload["operation"], "regenerate");
        assert_eq!(creates[1].payload["operation"], "continue");
        assert!(creates[1].payload.get("discard_later_turn_ids").is_none());
        assert_ne!(creates[0].command_id, creates[1].command_id);
    }

    #[test]
    fn case_c_conflict_when_turn_already_settled_returns_none_without_reissue() {
        let mock = MockStorage::start("c", |req, idx| match req.operation.as_str() {
            "turn.get" if idx == 0 => {
                MockReply::Ok(interrupted_turn("att-1", 3, "partial", &["continue"]))
            }
            "turn.get" => MockReply::Ok(json!({
                "turnId": "turn-1",
                "status": "completed",
                "currentAttemptId": "att-1",
                "projectionRevision": 4,
                "settlement": {"outcome": "completed", "resumeOptions": []},
            })),
            "turn.attempt.create" => MockReply::Err(
                "database_conflict",
                "attempt operation is not available for the current settlement",
            ),
            other => default_checkpoint_hit(other),
        });

        let got = try_dispatch_restart_successor(
            mock.ctx(),
            "conv-1",
            "turn-1",
            "att-1",
            Some(3),
            &Map::new(),
        );
        assert_eq!(got, None);
        assert_eq!(mock.calls("turn.attempt.create").len(), 1);
        assert!(mock.calls("turn.attempt.dispatch_worker").is_empty());
        assert_eq!(mock.calls("turn.get").len(), 2);
    }

    #[test]
    fn case_d_unresolved_conflict_without_revision_advance_fails_closed() {
        let mock = MockStorage::start("d", |req, _idx| match req.operation.as_str() {
            "turn.get" => MockReply::Ok(interrupted_turn("att-1", 3, "partial", &["continue"])),
            "turn.attempt.create" => MockReply::Err(
                "database_conflict",
                "attempt operation is not available for the current settlement",
            ),
            other => default_checkpoint_hit(other),
        });

        let got = try_dispatch_restart_successor(
            mock.ctx(),
            "conv-1",
            "turn-1",
            "att-1",
            Some(3),
            &Map::new(),
        );
        assert_eq!(got, None);
        assert_eq!(mock.calls("turn.attempt.create").len(), 1);
        assert!(mock.calls("turn.attempt.dispatch_worker").is_empty());
        assert_eq!(mock.calls("turn.get").len(), 2);
    }

    #[test]
    fn case_a1_dispatch_conflict_adopts_attempt_if_now_running() {
        let mock = MockStorage::start("a1-race", |req, idx| match req.operation.as_str() {
            "turn.get" if idx == 0 => {
                MockReply::Ok(interrupted_turn("att-1", 3, "partial", &["continue"]))
            }
            "turn.get" => MockReply::Ok(json!({
                "turnId": "turn-1",
                "status": "pending",
                "currentAttemptId": "att-2",
                "projectionRevision": 4,
                "settlement": {},
            })),
            "turn.attempt.create" => {
                MockReply::Err("database_conflict", "this turn already has a live attempt")
            }
            "turn.attempt.get" if idx == 0 => MockReply::Ok(json!({
                "attemptId": "att-2",
                "status": "pending",
                "taskId": "",
            })),
            "turn.attempt.get" => MockReply::Ok(json!({
                "attemptId": "att-2",
                "status": "running",
                "taskId": "conversation-attempt:att-2",
            })),
            "turn.attempt.dispatch_worker" => MockReply::Err(
                "database_conflict",
                "command_id was reused for a different request",
            ),
            other => default_checkpoint_hit(other),
        });

        let got = try_dispatch_restart_successor(
            mock.ctx(),
            "conv-1",
            "turn-1",
            "att-1",
            Some(3),
            &Map::new(),
        );
        assert_eq!(got.as_deref(), Some("att-2"));
        assert_eq!(mock.calls("turn.attempt.dispatch_worker").len(), 1);
        assert_eq!(mock.calls("turn.attempt.get").len(), 2);
    }

    #[test]
    fn reissue_conflict_with_new_successor_adopts_without_third_create() {
        let mock = MockStorage::start("b1-then-a2", |req, idx| match req.operation.as_str() {
            "turn.get" if idx == 0 => {
                MockReply::Ok(interrupted_turn("att-1", 3, "partial", &["continue"]))
            }
            "turn.get" if idx == 1 => {
                MockReply::Ok(interrupted_turn("att-1", 4, "partial", &["continue"]))
            }
            "turn.get" => MockReply::Ok(json!({
                "turnId": "turn-1",
                "status": "running",
                "currentAttemptId": "att-9",
                "projectionRevision": 5,
                "settlement": {},
            })),
            "turn.attempt.create" => MockReply::Err("turn_projection_stale", "The turn changed"),
            "turn.attempt.get" => MockReply::Ok(json!({
                "attemptId": "att-9",
                "status": "running",
                "taskId": "conversation-attempt:att-9",
            })),
            other => default_checkpoint_hit(other),
        });

        let got = try_dispatch_restart_successor(
            mock.ctx(),
            "conv-1",
            "turn-1",
            "att-1",
            Some(3),
            &Map::new(),
        );
        assert_eq!(got.as_deref(), Some("att-9"));
        assert_eq!(mock.calls("turn.attempt.create").len(), 2);
        assert!(mock.calls("turn.attempt.dispatch_worker").is_empty());
    }

    #[test]
    fn outcome_distinguishes_terminal_successor_and_already_settled_turn() {
        let mock_done = MockStorage::start("out-done", |req, idx| match req.operation.as_str() {
            "turn.get" if idx == 0 => {
                MockReply::Ok(interrupted_turn("att-1", 3, "partial", &["continue"]))
            }
            "turn.get" => MockReply::Ok(json!({
                "turnId": "turn-1",
                "status": "completed",
                "currentAttemptId": "att-2",
                "projectionRevision": 5,
                "settlement": {"outcome": "completed", "resumeOptions": []},
            })),
            "turn.attempt.create" => MockReply::Err("turn_in_progress", "in progress"),
            "turn.attempt.get" => MockReply::Ok(json!({
                "attemptId": "att-2",
                "status": "completed",
                "taskId": "conversation-attempt:att-2",
            })),
            other => default_checkpoint_hit(other),
        });
        assert_eq!(
            dispatch_or_reconcile_restart_successor(
                mock_done.ctx(),
                "conv-1",
                "turn-1",
                "att-1",
                Some(3),
                &Map::new(),
            ),
            RestartSuccessorOutcome::AlreadyTerminal {
                attempt_id: "att-2".into(),
                status: "completed".into(),
                error_detail: None,
            }
        );

        let mock_settled =
            MockStorage::start("out-settled", |req, idx| match req.operation.as_str() {
                "turn.get" if idx == 0 => {
                    MockReply::Ok(interrupted_turn("att-1", 3, "partial", &["continue"]))
                }
                "turn.get" => MockReply::Ok(json!({
                    "turnId": "turn-1",
                    "status": "cancelled",
                    "currentAttemptId": "att-1",
                    "projectionRevision": 4,
                    "settlement": {"outcome": "cancelled", "resumeOptions": []},
                })),
                "turn.attempt.create" => MockReply::Err("turn_lane_advanced", "lane advanced"),
                other => default_checkpoint_hit(other),
            });
        assert_eq!(
            dispatch_or_reconcile_restart_successor(
                mock_settled.ctx(),
                "conv-1",
                "turn-1",
                "att-1",
                Some(3),
                &Map::new(),
            ),
            RestartSuccessorOutcome::AlreadySettled
        );
    }

    #[test]
    fn command_ids_stay_bounded_and_distinct_on_reissue() {
        let limit = tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES;
        assert_eq!(super::execute_job::MAX_RECEIPT_COMMAND_ID_BYTES, limit);
        let cfg = Map::new();
        let long_id = "x".repeat(220);
        let ctrl_id = "att-1\x00\nbad";
        let utf8_id = "测".repeat(80);
        for attempt_id in ["att-1", long_id.as_str(), ctrl_id, utf8_id.as_str()] {
            let init = restart_initial_command_id(attempt_id);
            assert!(init.starts_with("restart-resume:"));
            assert!(init.len() + RESTART_DISPATCH_SUFFIX.len() <= limit);
            assert!(!init.bytes().any(|b| b.is_ascii_control()));

            let target = RestartSuccessorTarget {
                conversation_id: "conv-1",
                turn_id: "turn-1",
                attempt_id,
                config_map: &cfg,
                successor_cfg: json!({"a": 1, "b": 2}),
            };
            let r4_cont = restart_reissue_command_id(&target, "continue", 4);
            let r5_cont = restart_reissue_command_id(&target, "continue", 5);
            let r4_regen = restart_reissue_command_id(&target, "regenerate", 4);
            for cmd in [&r4_cont, &r5_cont, &r4_regen] {
                assert!(cmd.starts_with("restart-resume:"));
                assert!(cmd.len() + RESTART_DISPATCH_SUFFIX.len() <= limit);
                assert!(!cmd.bytes().any(|b| b.is_ascii_control()));
                assert_ne!(cmd, &init);
            }
            assert_ne!(r4_cont, r5_cont);
            assert_ne!(r4_cont, r4_regen);

            let reordered = RestartSuccessorTarget {
                successor_cfg: json!({"b": 2, "a": 1}),
                ..target
            };
            assert_eq!(
                r4_cont,
                restart_reissue_command_id(&reordered, "continue", 4)
            );
        }
    }

    #[test]
    fn retire_takeover_command_id_is_bounded_and_scoped() {
        let limit = tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES;
        assert_eq!(
            retire_takeover_command_id(7, "att-1", 9),
            "retire-takeover:att-1:9"
        );
        let exact_att = "a".repeat(limit - "retire-takeover::9".len());
        assert_eq!(
            retire_takeover_command_id(7, &exact_att, 9),
            format!("retire-takeover:{exact_att}:9")
        );
        let over_att = "a".repeat(limit - "retire-takeover::9".len() + 1);
        let utf8_att = "测".repeat(80);
        for bad in [
            over_att.as_str(),
            utf8_att.as_str(),
            "att\r1",
            "att\n1",
            "att\x001",
            "att\x7f1",
        ] {
            let a = retire_takeover_command_id(7, bad, 9);
            let b = retire_takeover_command_id(7, bad, 9);
            assert_eq!(a, b, "{bad:?}");
            assert!(a.len() <= limit, "{bad:?}: {a}");
            assert!(
                !a.bytes().any(|byte| byte.is_ascii_control()),
                "{bad:?}: {a:?}"
            );
            assert!(tofu_db::receipt::command_receipt_key(&a).is_ok());
            assert_ne!(a, retire_takeover_command_id(8, bad, 9));
            assert_ne!(a, retire_takeover_command_id(7, bad, 10));
        }
        let extreme = retire_takeover_command_id(u64::MAX, &"a".repeat(250), u64::MAX);
        assert!(extreme.len() <= limit);
        assert!(!extreme.bytes().any(|byte| byte.is_ascii_control()));
    }

    #[test]
    fn active_turn_registry_deferred_attempt_helpers_and_same_pid_recovery() {
        let reg = ActiveTurnRegistry::new();
        assert!(!reg.is_deferred_attempt("att-def-1"));
        assert!(!reg.take_deferred_attempt("att-def-1"));
        reg.mark_deferred_attempt("att-def-1");
        assert!(reg.is_deferred_attempt("att-def-1"));
        assert!(reg.take_deferred_attempt("att-def-1"));
        assert!(!reg.is_deferred_attempt("att-def-1"));
        assert!(!reg.take_deferred_attempt("att-def-1"));

        let same_pid_attempt = json!({
            "attemptId": "att-live",
            "config": {
                WORKER_EXECUTION_CONFIG_KEY: {
                    "process": { "pid": std::process::id() }
                }
            }
        });
        let claim = WorkerClaim {
            worker_id: "w-1".into(),
            fencing_token: 3,
        };

        // 1. Same-PID attempt still actively registered in `ActiveTurnRegistry`:
        //    must fail closed without issuing ANY storage retirement or job finish.
        let live_mock = MockStorage::start("same-pid-live", |req, _| {
            panic!(
                "live same-PID attempt must not touch storage, got {}",
                req.operation
            );
        });
        let _live_guard = live_mock
            .ctx()
            .registry
            .register(crate::engine::resident::ActiveTurnRegistration {
                owner_user_id: 7,
                task_id: "task-live".into(),
                conversation_id: "conv-1".into(),
                turn_id: "turn-1".into(),
                attempt_id: "att-live".into(),
                status: "running".into(),
                cancel: CancelToken::new(),
                pid: Some(std::process::id()),
            })
            .unwrap();
        assert!(live_mock.ctx().registry.has_live_attempt("att-live"));
        recover_crashed_running_attempt(
            live_mock.ctx(),
            &json!({"status": "claimed"}),
            "task-live",
            &claim,
            &same_pid_attempt,
            "conv-1",
            "turn-1",
            "att-live",
        );

        // 2. Same-PID deferred attempt whose terminal commit ALREADY landed in
        //    storage (`completed`): must finish the worker job as `succeeded`
        //    without retiring the attempt as `server_restart`.
        let completed_job_code = Arc::new(Mutex::new(Option::<String>::None));
        let completed_job_code_w = Arc::clone(&completed_job_code);
        let completed_mock = MockStorage::start("same-pid-already-completed", move |req, _| {
            match req.operation.as_str() {
                "turn.attempt.get" => MockReply::Ok(json!({
                    "attemptId": "att-done",
                    "status": "completed",
                })),
                "worker_job.complete" => {
                    assert_eq!(req.payload["terminal_status"], "succeeded");
                    *completed_job_code_w.lock().unwrap() =
                        req.payload["error"]["code"].as_str().map(str::to_owned);
                    MockReply::Ok(json!({"ok": true, "job": {"status": "succeeded"}}))
                }
                "queue.list" | "queue.dequeue" => MockReply::Ok(json!([])),
                other => panic!("unexpected op during already-terminal deferred recovery: {other}"),
            }
        });
        completed_mock
            .ctx()
            .registry
            .mark_deferred_attempt("att-done");
        recover_crashed_running_attempt(
            completed_mock.ctx(),
            &json!({"status": "suspended"}),
            "task-done",
            &claim,
            &json!({
                "attemptId": "att-done",
                "config": {
                    WORKER_EXECUTION_CONFIG_KEY: {
                        "process": { "pid": std::process::id() }
                    }
                }
            }),
            "conv-1",
            "turn-1",
            "att-done",
        );
        assert_eq!(
            completed_job_code.lock().unwrap().as_deref(),
            Some("deferred_attempt_already_terminal")
        );
        assert!(
            !completed_mock
                .ctx()
                .registry
                .is_deferred_attempt("att-done"),
            "deferred flag must be consumed on recovery"
        );

        // 3. Same-PID deferred attempt still `running` in storage: must retire
        //    with `cause: "deferred_terminal_recovery"` (NEVER `server_restart`)
        //    and close the job with `deferred_terminal_recovery_retired`.
        let saw_cause = Arc::new(Mutex::new(Option::<String>::None));
        let saw_job_code = Arc::new(Mutex::new(Option::<String>::None));
        let saw_cause_w = Arc::clone(&saw_cause);
        let saw_job_code_w = Arc::clone(&saw_job_code);
        let deferred_running_mock =
            MockStorage::start("same-pid-deferred-running", move |req, _| {
                match req.operation.as_str() {
                    "turn.attempt.get" => MockReply::Ok(json!({
                        "attemptId": "att-def",
                        "conversationId": "conv-1",
                        "turnId": "turn-1",
                        "taskId": "task-def",
                        "status": "running",
                    })),
                    "turn.get" => MockReply::Ok(json!({
                        "turnId": "turn-1",
                        "currentAttemptId": "att-def",
                        "projectionRevision": 2,
                        "projection": {},
                        "settlement": {"outcome": "interrupted", "resumeOptions": []},
                    })),
                    "worker_job.claim_state" => MockReply::Ok(json!({"ok": true})),
                    "event.list" => MockReply::Ok(json!([])),
                    "turn.event.record" => {
                        let cause = req.payload["settlement"]["cause"]
                            .as_str()
                            .unwrap_or("")
                            .to_owned();
                        *saw_cause_w.lock().unwrap() = Some(cause);
                        MockReply::Ok(json!({"applied": true}))
                    }
                    "turn.resume.plan.read" => MockReply::Ok(json!({
                        "status": "source_pinned",
                        "conversationId": "conv-1",
                        "turnId": "turn-1",
                        "attemptId": "att-def",
                        "projectionRevision": 2,
                        "sourceStatus": "interrupted",
                    })),
                    "worker_job.complete" => {
                        let code = req.payload["error"]["code"]
                            .as_str()
                            .unwrap_or("")
                            .to_owned();
                        *saw_job_code_w.lock().unwrap() = Some(code);
                        MockReply::Ok(json!({"ok": true, "job": {"status": "cancelled"}}))
                    }
                    "queue.list" | "queue.dequeue" | "compaction_archive.list" => {
                        MockReply::Ok(json!([]))
                    }
                    _other => MockReply::Err("not_found", "unexpected storage op"),
                }
            });
        deferred_running_mock
            .ctx()
            .registry
            .mark_deferred_attempt("att-def");
        recover_crashed_running_attempt(
            deferred_running_mock.ctx(),
            &json!({"status": "suspended"}),
            "task-def",
            &claim,
            &json!({
                "attemptId": "att-def",
                "config": {
                    WORKER_EXECUTION_CONFIG_KEY: {
                        "process": { "pid": std::process::id() }
                    }
                }
            }),
            "conv-1",
            "turn-1",
            "att-def",
        );
        assert_eq!(
            saw_cause.lock().unwrap().as_deref(),
            Some("deferred_terminal_recovery"),
            "same-PID deferred attempt must never stamp phantom server_restart"
        );
        assert_eq!(
            saw_job_code.lock().unwrap().as_deref(),
            Some("deferred_terminal_recovery_retired")
        );
    }

    #[test]
    fn recover_crashed_running_attempt_refuses_missing_pid_live_registry_attempt() {
        // 缺PID + suspended + attempt running, but attempt is still live in this
        // process registry: real in-flight must NOT be prematurely retired.
        let touched = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let touched_w = Arc::clone(&touched);
        let mock = MockStorage::start("no-pid-live-registry", move |_req, _| {
            touched_w.store(true, Ordering::SeqCst);
            MockReply::Err(
                "unexpected",
                "live missing-PID attempt must not touch storage",
            )
        });
        let _live_guard = mock
            .ctx()
            .registry
            .register(crate::engine::resident::ActiveTurnRegistration {
                owner_user_id: 7,
                task_id: "task-nopid-live".into(),
                conversation_id: "conv-1".into(),
                turn_id: "turn-1".into(),
                attempt_id: "att-nopid-live".into(),
                status: "running".into(),
                cancel: CancelToken::new(),
                pid: Some(std::process::id()),
            })
            .unwrap();
        assert!(mock.ctx().registry.has_live_attempt("att-nopid-live"));
        recover_crashed_running_attempt(
            mock.ctx(),
            &json!({"status": "suspended"}),
            "task-nopid-live",
            &WorkerClaim {
                worker_id: "w-1".into(),
                fencing_token: 3,
            },
            &json!({
                "attemptId": "att-nopid-live",
                "status": "running",
                "config": {}
            }),
            "conv-1",
            "turn-1",
            "att-nopid-live",
        );
        assert!(
            !touched.load(Ordering::SeqCst),
            "real in-flight missing-PID attempt must not be prematurely retired"
        );
    }

    #[test]
    fn recover_crashed_running_attempt_recovers_missing_pid_suspended_orphan_without_live_registry()
    {
        // 缺PID + suspended + attempt running, no live registry, valid claim:
        // dead/orphaned attempt can be recovered (no in-process liveness proof).
        let saw_cause = Arc::new(Mutex::new(Option::<String>::None));
        let saw_job_code = Arc::new(Mutex::new(Option::<String>::None));
        let saw_cause_w = Arc::clone(&saw_cause);
        let saw_job_code_w = Arc::clone(&saw_job_code);
        let mock = MockStorage::start("no-pid-orphan-recover", move |req, _| {
            match req.operation.as_str() {
                "turn.attempt.get" => MockReply::Ok(json!({
                    "attemptId": "att-orphan",
                    "conversationId": "conv-1",
                    "turnId": "turn-1",
                    "taskId": "task-orphan",
                    "status": "running",
                })),
                "turn.get" => MockReply::Ok(json!({
                    "turnId": "turn-1",
                    "currentAttemptId": "att-orphan",
                    "projectionRevision": 2,
                    "projection": {},
                    "settlement": {"outcome": "interrupted", "resumeOptions": []},
                })),
                "worker_job.claim_state" => MockReply::Ok(json!({"ok": true})),
                "event.list" => MockReply::Ok(json!([])),
                "turn.event.record" => {
                    let cause = req.payload["settlement"]["cause"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned();
                    *saw_cause_w.lock().unwrap() = Some(cause);
                    MockReply::Ok(json!({"applied": true}))
                }
                "turn.resume.plan.read" => MockReply::Ok(json!({
                    "status": "source_pinned",
                    "conversationId": "conv-1",
                    "turnId": "turn-1",
                    "attemptId": "att-orphan",
                    "projectionRevision": 2,
                    "sourceStatus": "interrupted",
                })),
                "worker_job.complete" => {
                    let code = req.payload["error"]["code"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned();
                    *saw_job_code_w.lock().unwrap() = Some(code);
                    MockReply::Ok(json!({"ok": true, "job": {"status": "cancelled"}}))
                }
                "queue.list" | "queue.dequeue" | "compaction_archive.list" => {
                    MockReply::Ok(json!([]))
                }
                _other => MockReply::Err("not_found", "unexpected storage op"),
            }
        });
        recover_crashed_running_attempt(
            mock.ctx(),
            &json!({"status": "suspended"}),
            "task-orphan",
            &WorkerClaim {
                worker_id: "w-1".into(),
                fencing_token: 3,
            },
            &json!({
                "attemptId": "att-orphan",
                "status": "running",
                "config": {}
            }),
            "conv-1",
            "turn-1",
            "att-orphan",
        );
        assert_eq!(
            saw_cause.lock().unwrap().as_deref(),
            Some("deferred_terminal_recovery"),
            "suspended no-PID orphan should recover via deferred_terminal_recovery, not server_restart"
        );
        assert_eq!(
            saw_job_code.lock().unwrap().as_deref(),
            Some("deferred_terminal_recovery_retired")
        );
    }

    #[test]
    fn recover_crashed_running_attempt_storage_fault_does_not_replay_or_fake_success() {
        // 缺PID + claimed (not suspended) + attempt running, no live registry, valid claim.
        // Storage fault during retirement: no side-effect replay, no fake success.
        // Re-read shows attempt already terminal => close job as failed with storage error.
        let attempt_gets = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempt_gets_w = Arc::clone(&attempt_gets);
        let saw_job_code = Arc::new(Mutex::new(Option::<String>::None));
        let saw_job_status = Arc::new(Mutex::new(Option::<String>::None));
        let saw_job_code_w = Arc::clone(&saw_job_code);
        let saw_job_status_w = Arc::clone(&saw_job_status);
        let event_record_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let event_record_calls_w = Arc::clone(&event_record_calls);
        let mock = MockStorage::start("no-pid-storage-fault", move |req, _| {
            match req.operation.as_str() {
                "turn.attempt.get" => {
                    let n = attempt_gets_w.fetch_add(1, Ordering::SeqCst);
                    let status = if n == 0 { "running" } else { "interrupted" };
                    MockReply::Ok(json!({
                        "attemptId": "att-fault",
                        "conversationId": "conv-1",
                        "turnId": "turn-1",
                        "taskId": "task-fault",
                        "status": status,
                        "config": {}
                    }))
                }
                "turn.get" => MockReply::Ok(json!({
                    "turnId": "turn-1",
                    "currentAttemptId": "att-fault",
                    "projectionRevision": 2,
                    "projection": {},
                    "settlement": {"outcome": "interrupted", "resumeOptions": []},
                })),
                "worker_job.claim_state" => MockReply::Ok(json!({"ok": true})),
                "event.list" => MockReply::Ok(json!([])),
                "turn.event.record" => {
                    event_record_calls_w.fetch_add(1, Ordering::SeqCst);
                    MockReply::Err("unavailable", "injected storage fault")
                }
                "turn.resume.plan.read" => MockReply::Ok(json!({
                    "status": "source_pinned",
                    "conversationId": "conv-1",
                    "turnId": "turn-1",
                    "attemptId": "att-fault",
                    "projectionRevision": 2,
                    "sourceStatus": "interrupted",
                })),
                "worker_job.complete" => {
                    *saw_job_status_w.lock().unwrap() =
                        req.payload["terminal_status"].as_str().map(str::to_owned);
                    *saw_job_code_w.lock().unwrap() =
                        req.payload["error"]["code"].as_str().map(str::to_owned);
                    MockReply::Ok(json!({"ok": true, "job": {"status": "failed"}}))
                }
                "queue.list" | "queue.dequeue" | "compaction_archive.list" => {
                    MockReply::Ok(json!([]))
                }
                _other => MockReply::Err("not_found", "unexpected storage op"),
            }
        });
        recover_crashed_running_attempt(
            mock.ctx(),
            &json!({"status": "claimed"}),
            "task-fault",
            &WorkerClaim {
                worker_id: "w-1".into(),
                fencing_token: 3,
            },
            &json!({
                "attemptId": "att-fault",
                "status": "running",
                "config": {}
            }),
            "conv-1",
            "turn-1",
            "att-fault",
        );
        assert!(
            event_record_calls.load(Ordering::SeqCst) >= 1,
            "retirement should have been attempted"
        );
        assert_eq!(
            saw_job_status.lock().unwrap().as_deref(),
            Some("failed"),
            "storage fault with non-live source must not fake success"
        );
        assert_eq!(
            saw_job_code.lock().unwrap().as_deref(),
            Some("storage_failure"),
            "error should surface storage failure, not replay side effects"
        );
    }

    #[test]
    fn retire_dead_external_runtime_attempt_advertises_only_regenerate_without_checkpoint() {
        let saw_options = Arc::new(Mutex::new(Vec::<Value>::new()));
        let saw_options_w = Arc::clone(&saw_options);
        let mock = MockStorage::start("retire-ext-no-ckpt", move |req, _| {
            match req.operation.as_str() {
                "turn.attempt.get" => MockReply::Ok(json!({
                    "attemptId": "att-ext",
                    "conversationId": "conv-ext",
                    "turnId": "turn-ext",
                    "taskId": "conversation-attempt:att-ext",
                    "status": "running",
                    "config": {
                        "model": "opencode-go/muse-ember-1.1",
                        "externalRuntime": {"runtime": "opencode_acp", "subscription": "opencode"},
                    },
                })),
                "turn.get" => MockReply::Ok(json!({
                    "turnId": "turn-ext",
                    "currentAttemptId": "att-ext",
                    "projectionRevision": 4,
                    "projection": {"content": "", "thinking": "", "toolRounds": []},
                    "settlement": {},
                })),
                "worker_job.claim_state" => MockReply::Ok(json!({"ok": true})),
                "event.list" => MockReply::Ok(json!([])),
                "compaction_archive.get" => {
                    MockReply::Err("database_not_found", "no checkpoint archive")
                }
                "turn.event.record" => {
                    if let Some(opts) = req.payload["settlement"]["resumeOptions"].as_array() {
                        *saw_options_w.lock().unwrap() = opts.clone();
                    }
                    MockReply::Ok(json!({"applied": true}))
                }
                "turn.resume.plan.read" => MockReply::Ok(json!({
                    "status": "source_pinned",
                    "conversationId": "conv-ext",
                    "turnId": "turn-ext",
                    "attemptId": "att-ext",
                    "projectionRevision": 4,
                    "sourceStatus": "interrupted",
                })),
                _ => MockReply::Err("not_found", "unexpected"),
            }
        });
        let claim = WorkerClaim {
            worker_id: "worker-test".into(),
            fencing_token: 9,
        };
        let retired = crate::engine::recovery::retire_dead_source_attempt(
            &mock.ctx().client,
            &crate::engine::recovery::RetireSourceRequest {
                owner_user_id: mock.ctx().owner_user_id,
                conversation_id: "conv-ext".into(),
                turn_id: "turn-ext".into(),
                source_attempt_id: "att-ext".into(),
                proof: crate::engine::recovery::DeadProcessProof::WorkerTakeoverClaim(claim),
                cause: "deferred_terminal_recovery".into(),
                now_ms: 1_800_000_000_000,
                command_id: "retire-ext-1".into(),
            },
        )
        .expect("retiring dead external attempt must succeed");
        assert_eq!(retired.source_status, "interrupted");
        assert_eq!(
            *saw_options.lock().unwrap(),
            vec![json!({"operation": "regenerate", "anchor": {"type": "turn_start"}})],
            "external-runtime attempt without a checkpoint must not advertise continue/checkpoint_resume"
        );
    }

    #[test]
    fn retire_dead_produced_native_attempt_gates_continue_on_actual_checkpoint() {
        for (tag, has_checkpoint, expected_ops) in [
            ("no-ckpt", false, vec!["regenerate"]),
            (
                "with-ckpt",
                true,
                vec!["continue", "checkpoint_resume", "regenerate"],
            ),
        ] {
            let saw_options = Arc::new(Mutex::new(Vec::<Value>::new()));
            let saw_options_w = Arc::clone(&saw_options);
            let mock = MockStorage::start(tag, move |req, _| match req.operation.as_str() {
                "turn.attempt.get" => MockReply::Ok(json!({
                    "attemptId": "att-native",
                    "conversationId": "conv-native",
                    "turnId": "turn-native",
                    "taskId": "conversation-attempt:att-native",
                    "status": "running",
                    "config": {"model": "gemini-4-neon"},
                })),
                "turn.get" => MockReply::Ok(json!({
                    "turnId": "turn-native",
                    "currentAttemptId": "att-native",
                    "projectionRevision": 7,
                    "projection": {
                        "content": "",
                        "thinking": "planning",
                        "toolRounds": [{"toolCallId": "c1", "toolName": "list_files", "status": "searching"}],
                        "usage": {"rounds": 1, "totalTokens": 500},
                    },
                    "settlement": {},
                })),
                "worker_job.claim_state" => MockReply::Ok(json!({"ok": true})),
                "event.list" => MockReply::Ok(json!([])),
                "compaction_archive.get" if has_checkpoint => MockReply::Ok(json!({
                    "archive": {
                        "resultStatus": "completed",
                        "taskId": "conversation-attempt:att-native",
                        "receipt": {
                            "implementation": "suspended_working_context",
                            "trigger": "checkpoint",
                            "turnId": "turn-native",
                            "attemptId": "att-native",
                        },
                    },
                })),
                "compaction_archive.get" => {
                    MockReply::Err("database_not_found", "no checkpoint archive")
                }
                "compaction_archive.list" => MockReply::Ok(json!({"archives": []})),
                "turn.event.record" => {
                    if let Some(opts) = req.payload["settlement"]["resumeOptions"].as_array() {
                        *saw_options_w.lock().unwrap() = opts.clone();
                    }
                    MockReply::Ok(json!({"applied": true}))
                }
                "turn.resume.plan.read" => MockReply::Ok(json!({
                    "status": "source_pinned",
                    "conversationId": "conv-native",
                    "turnId": "turn-native",
                    "attemptId": "att-native",
                    "projectionRevision": 7,
                    "sourceStatus": "interrupted",
                })),
                _ => MockReply::Err("not_found", "unexpected"),
            });
            let claim = WorkerClaim {
                worker_id: "worker-test".into(),
                fencing_token: 11,
            };
            let retired = crate::engine::recovery::retire_dead_source_attempt(
                &mock.ctx().client,
                &crate::engine::recovery::RetireSourceRequest {
                    owner_user_id: mock.ctx().owner_user_id,
                    conversation_id: "conv-native".into(),
                    turn_id: "turn-native".into(),
                    source_attempt_id: "att-native".into(),
                    proof: crate::engine::recovery::DeadProcessProof::WorkerTakeoverClaim(claim),
                    cause: "server_restart".into(),
                    now_ms: 1_800_000_000_000,
                    command_id: format!("retire-native-{tag}"),
                },
            )
            .expect("retiring dead produced native attempt must succeed");
            assert_eq!(retired.source_status, "interrupted");
            let ops: Vec<String> = saw_options
                .lock()
                .unwrap()
                .iter()
                .filter_map(|o| o["operation"].as_str().map(str::to_owned))
                .collect();
            assert_eq!(ops, expected_ops, "case {tag}");
        }
    }

    #[test]
    fn load_initial_messages_recovers_legacy_null_parent_turn_on_main_lane_including_paged_turns() {
        let t0 = json!({
            "turnId": "t0",
            "laneId": "main",
            "ordinal": 0,
            "parentTurnId": null,
            "actor": "human",
            "kind": "input",
            "status": "completed",
            "projection": {"content": "first question"},
        });
        let t1_full = json!({
            "turnId": "t1",
            "laneId": "main",
            "ordinal": 1,
            "parentTurnId": "t0",
            "actor": "assistant",
            "kind": "reply",
            "status": "completed",
            "projection": {"content": "detailed round 1 diagnosis"},
        });
        let t1_paged = json!({
            "pagedTurn": {
                "turnId": "t1",
                "laneId": "main",
                "ordinal": 1,
                "parentTurnId": "t0",
                "actor": "assistant",
                "kind": "reply",
                "status": "completed",
                "projection": {"content": "truncated"},
            }
        });
        let t2 = json!({
            "turnId": "t2",
            "laneId": "main",
            "ordinal": 2,
            "parentTurnId": null,
            "actor": "human",
            "kind": "input",
            "status": "completed",
            "projection": {"content": "可以，根源性修复"},
        });
        let t3 = json!({
            "turnId": "t3",
            "laneId": "main",
            "ordinal": 3,
            "parentTurnId": "t2",
            "actor": "assistant",
            "kind": "reply",
            "status": "pending",
            "projection": {"content": ""},
        });
        let t0_c = t0.clone();
        let t1_full_c = t1_full.clone();
        let t1_paged_c = t1_paged.clone();
        let t2_c = t2.clone();
        let t3_c = t3.clone();
        let mock = MockStorage::start("legacy-null-parent-main", move |req, _| {
            match req.operation.as_str() {
                "turn.context.read" => MockReply::Ok(json!({
                    "supported": true,
                    "turns": [t0_c, t1_paged_c, t2_c, t3_c],
                    "nextTurnId": null,
                })),
                "turn.get" => match req.payload["turn_id"].as_str() {
                    Some("t1") => MockReply::Ok(t1_full_c.clone()),
                    Some("t0") => MockReply::Ok(t0_c.clone()),
                    Some("t2") => MockReply::Ok(t2_c.clone()),
                    _ => MockReply::Err("database_not_found", "missing turn"),
                },
                _ => MockReply::Err("database_protocol_error", "unexpected op"),
            }
        });

        let messages = load_initial_messages(
            &mock.ctx().client,
            mock.ctx().owner_user_id,
            "mxxtr070bhr8bl",
            &t3,
            &Map::new(),
        )
        .expect("legacy main-lane history must be reconstructed completely");
        let summary: Vec<(Role, String)> =
            messages.into_iter().map(|m| (m.role, m.content)).collect();
        assert_eq!(
            summary,
            vec![
                (Role::User, "first question".to_owned()),
                (Role::Assistant, "detailed round 1 diagnosis".to_owned()),
                (Role::User, "可以，根源性修复".to_owned()),
            ]
        );
    }

    #[test]
    fn load_initial_messages_respects_fresh_plan_execution_boundary_even_with_main_lane_predecessors(
    ) {
        let t0 = json!({
            "turnId": "t0",
            "laneId": "main",
            "ordinal": 0,
            "parentTurnId": null,
            "actor": "human",
            "kind": "input",
            "status": "completed",
            "projection": {"content": "old planning question"},
        });
        let t1 = json!({
            "turnId": "t1",
            "laneId": "main",
            "ordinal": 1,
            "parentTurnId": "t0",
            "actor": "planner",
            "kind": "plan",
            "status": "completed",
            "projection": {"content": "<proposed_plan>step 1</proposed_plan>"},
        });
        let t2 = json!({
            "turnId": "t2",
            "laneId": "main",
            "ordinal": 2,
            "parentTurnId": null,
            "actor": "human",
            "kind": "plan_execution",
            "status": "completed",
            "projection": {
                "content": "",
                "planExecution": {
                    "planText": "Execute step 1",
                    "contextMode": "fresh",
                    "sourceTurnId": "t1",
                    "sourceProjectionRevision": 1,
                    "planHash": "0".repeat(64),
                    "acceptedAt": 1_700_000_000_000u64,
                },
            },
        });
        let t3 = json!({
            "turnId": "t3",
            "laneId": "main",
            "ordinal": 3,
            "parentTurnId": "t2",
            "actor": "assistant",
            "kind": "plan_execution_result",
            "status": "pending",
            "projection": {"content": ""},
        });
        let t0_c = t0.clone();
        let t1_c = t1.clone();
        let t2_c = t2.clone();
        let t3_c = t3.clone();
        let mock = MockStorage::start("fresh-plan-boundary", move |req, _| {
            match req.operation.as_str() {
                "turn.context.read" => MockReply::Ok(json!({
                    "supported": true,
                    "turns": [t0_c, t1_c, t2_c, t3_c],
                    "nextTurnId": null,
                })),
                _ => MockReply::Err("database_protocol_error", "unexpected op"),
            }
        });

        let messages = load_initial_messages(
            &mock.ctx().client,
            mock.ctx().owner_user_id,
            "conv-fresh-plan",
            &t3,
            &Map::new(),
        )
        .expect("fresh plan execution must succeed");
        assert_eq!(
            messages.len(),
            1,
            "fresh plan boundary must not leak earlier main turns"
        );
        assert_eq!(messages[0].role, Role::User);
        assert!(messages[0].content.contains("Execute step 1"));
    }

    #[test]
    fn load_trailing_user_messages_from_parent_is_o1_and_recovers_empty_failed_assistant() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let u1 = json!({
            "turnId": "u1", "laneId": "main", "ordinal": 0, "parentTurnId": null,
            "actor": "human", "kind": "input", "status": "completed",
            "projection": {"content": "first question"},
        });
        let a1 = json!({
            "turnId": "a1", "laneId": "main", "ordinal": 1, "parentTurnId": "u1",
            "actor": "assistant", "kind": "reply", "status": "done",
            "projection": {"content": "first answer"},
        });
        let u2 = json!({
            "turnId": "u2", "laneId": "main", "ordinal": 2, "parentTurnId": "a1",
            "actor": "human", "kind": "input", "status": "completed",
            "projection": {"content": "second question"},
        });
        let a2_failed_empty = json!({
            "turnId": "a2", "laneId": "main", "ordinal": 3, "parentTurnId": "u2",
            "actor": "assistant", "kind": "reply", "status": "error",
            "projection": {"content": ""},
        });
        let u3 = json!({
            "turnId": "u3", "laneId": "main", "ordinal": 4, "parentTurnId": "a2",
            "actor": "human", "kind": "input", "status": "completed",
            "projection": {"content": "third question"},
        });
        let r1 = json!({"turnId": "r1", "laneId": "main", "ordinal": 1, "parentTurnId": "u1"});
        let r2 = json!({"turnId": "r2", "laneId": "main", "ordinal": 3, "parentTurnId": "u2"});
        let r3 = json!({"turnId": "r3", "laneId": "main", "ordinal": 5, "parentTurnId": "u3"});

        let turn_get_calls = Arc::new(AtomicUsize::new(0));
        let turn_get_calls_c = Arc::clone(&turn_get_calls);
        let a1_c = a1.clone();
        let u2_c = u2.clone();
        let a2_c = a2_failed_empty.clone();
        let mock = MockStorage::start("trailing-user-o1", move |req, _| {
            match req.operation.as_str() {
                "turn.get" => {
                    turn_get_calls_c.fetch_add(1, Ordering::SeqCst);
                    match req.payload["turn_id"].as_str() {
                        Some("a1") => MockReply::Ok(a1_c.clone()),
                        Some("u2") => MockReply::Ok(u2_c.clone()),
                        Some("a2") => MockReply::Ok(a2_c.clone()),
                        other => panic!("must never read historical ancestor {other:?}"),
                    }
                }
                other => panic!("O(1) trailing loader must not call {other}"),
            }
        });

        // 1) Turn 1: prefetched ordinal-0 parent hydrates in 0 storage RPCs.
        let m1 = load_trailing_user_messages_from_parent(
            &mock.ctx().client,
            mock.ctx().owner_user_id,
            "conv-o1",
            &r1,
            &Map::new(),
            Some(&u1),
        )
        .unwrap()
        .expect("Turn 1 must hydrate from prefetched parent");
        assert_eq!(m1.len(), 1);
        assert_eq!(m1[0].content, "first question");
        assert_eq!(turn_get_calls.load(Ordering::SeqCst), 0);

        // 2) Normal Turn 2: prefetched U2 + single `turn.get(a1)` stops at settled A1
        //    without ever reading U1 or paginating `turn.context.read`.
        let m2 = load_trailing_user_messages_from_parent(
            &mock.ctx().client,
            mock.ctx().owner_user_id,
            "conv-o1",
            &r2,
            &Map::new(),
            Some(&u2),
        )
        .unwrap()
        .expect("Turn 2 must hydrate O(1)");
        assert_eq!(m2.len(), 1);
        assert_eq!(m2[0].content, "second question");
        assert_eq!(turn_get_calls.load(Ordering::SeqCst), 1);

        // 3) Recovery after empty failed assistant A2: walks through A2 -> U2 -> settled A1.
        let m3 = load_trailing_user_messages_from_parent(
            &mock.ctx().client,
            mock.ctx().owner_user_id,
            "conv-o1",
            &r3,
            &Map::new(),
            Some(&u3),
        )
        .unwrap()
        .expect("Turn 3 must recover U2 and U3 across empty failed A2");
        let texts: Vec<&str> = m3.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(texts, vec!["second question", "third question"]);
    }

    #[test]
    fn load_initial_messages_recovers_legacy_main_chain_from_branch_lane_and_skips_deleted_ancestor(
    ) {
        let t0 = json!({
            "turnId": "t0",
            "laneId": "main",
            "ordinal": 0,
            "parentTurnId": null,
            "actor": "human",
            "kind": "input",
            "status": "completed",
            "projection": {"content": "r1 user"},
        });
        let t1 = json!({
            "turnId": "t1",
            "laneId": "main",
            "ordinal": 1,
            "parentTurnId": "t0",
            "actor": "assistant",
            "kind": "reply",
            "status": "completed",
            "projection": {"content": "r1 assistant"},
        });
        let t2 = json!({
            "turnId": "t2",
            "laneId": "main",
            "ordinal": 2,
            "parentTurnId": null,
            "actor": "human",
            "kind": "input",
            "status": "completed",
            "projection": {"content": "r2 user"},
        });
        let t3 = json!({
            "turnId": "t3",
            "laneId": "main",
            "ordinal": 3,
            "parentTurnId": "t2",
            "actor": "assistant",
            "kind": "reply",
            "status": "completed",
            "projection": {"content": "r2 assistant"},
        });
        let b0 = json!({
            "turnId": "b0",
            "laneId": "branch-1",
            "ordinal": 0,
            "parentTurnId": "t3",
            "actor": "human",
            "kind": "input",
            "status": "completed",
            "projection": {"content": "branch question"},
        });
        let b1 = json!({
            "turnId": "b1",
            "laneId": "branch-1",
            "ordinal": 1,
            "parentTurnId": "b0",
            "actor": "assistant",
            "kind": "branch_reply",
            "status": "pending",
            "projection": {"content": ""},
        });
        let t0_c = t0.clone();
        let t1_c = t1.clone();
        let t2_c = t2.clone();
        let t3_c = t3.clone();
        let b0_c = b0.clone();
        let mock = MockStorage::start("branch-over-legacy-main", move |req, _| {
            match req.operation.as_str() {
                "turn.context.read" => {
                    assert_eq!(req.payload["turn_id"], "t2");
                    MockReply::Ok(json!({
                        "supported": true,
                        "turns": [t0_c, t1_c, t2_c],
                        "nextTurnId": null,
                    }))
                }
                "turn.get" => match req.payload["turn_id"].as_str() {
                    Some("b0") => MockReply::Ok(b0_c.clone()),
                    Some("t3") => MockReply::Ok(t3_c.clone()),
                    Some("t2") => MockReply::Ok(t2_c.clone()),
                    Some("t1") => MockReply::Ok(t1_c.clone()),
                    Some("t0") => MockReply::Ok(t0_c.clone()),
                    _ => MockReply::Err("database_not_found", "missing turn"),
                },
                _ => MockReply::Err("database_protocol_error", "unexpected op"),
            }
        });
        let messages = load_initial_messages(
            &mock.ctx().client,
            mock.ctx().owner_user_id,
            "conv-branch-legacy",
            &b1,
            &Map::new(),
        )
        .expect("branch lane over legacy main chain must recover full history");
        let summary: Vec<(Role, String)> =
            messages.into_iter().map(|m| (m.role, m.content)).collect();
        assert_eq!(
            summary,
            vec![
                (Role::User, "r1 user".to_owned()),
                (Role::Assistant, "r1 assistant".to_owned()),
                (Role::User, "r2 user".to_owned()),
                (Role::Assistant, "r2 assistant".to_owned()),
                (Role::User, "branch question".to_owned()),
            ]
        );

        // Deleted intermediate turn on main lane: fall back to surviving predecessor instead of failing,
        // while a transient storage timeout must still propagate as Err.
        let d_t0 = json!({
            "turnId": "t0", "laneId": "main", "ordinal": 0, "parentTurnId": null,
            "actor": "human", "kind": "input", "status": "completed",
            "projection": {"content": "surviving t0"},
        });
        let d_t2 = json!({
            "turnId": "t2", "laneId": "main", "ordinal": 2, "parentTurnId": "deleted-t1",
            "actor": "human", "kind": "input", "status": "completed",
            "projection": {"content": "surviving t2"},
        });
        let d_t3 = json!({
            "turnId": "t3", "laneId": "main", "ordinal": 3, "parentTurnId": "t2",
            "actor": "assistant", "kind": "reply", "status": "pending",
            "projection": {"content": ""},
        });
        let d_t0_c = d_t0.clone();
        let d_t2_c = d_t2.clone();
        let d_t3_c = d_t3.clone();
        let del_mock = MockStorage::start("deleted-ancestor-main", move |req, _| {
            match req.operation.as_str() {
                "turn.context.read" => MockReply::Ok(json!({
                    "supported": true,
                    "turns": [d_t0_c, d_t2_c, d_t3_c],
                    "nextTurnId": null,
                })),
                "turn.get" => match req.payload["turn_id"].as_str() {
                    Some("deleted-t1") => MockReply::Err("database_not_found", "Turn not found"),
                    _ => MockReply::Err("database_not_found", "missing turn"),
                },
                _ => MockReply::Err("database_protocol_error", "unexpected op"),
            }
        });
        let del_messages = load_initial_messages(
            &del_mock.ctx().client,
            del_mock.ctx().owner_user_id,
            "conv-deleted-ancestor",
            &d_t3,
            &Map::new(),
        )
        .expect("deleted ancestor on main lane must fall back to surviving predecessor");
        let del_summary: Vec<(Role, String)> = del_messages
            .into_iter()
            .map(|m| (m.role, m.content))
            .collect();
        assert_eq!(
            del_summary,
            vec![
                (Role::User, "surviving t0".to_owned()),
                (Role::User, "surviving t2".to_owned()),
            ]
        );

        let timeout_t2 = json!({
            "turnId": "t2", "laneId": "main", "ordinal": 2, "parentTurnId": null,
            "actor": "human", "kind": "input", "status": "completed",
            "projection": {"content": "r2 user"},
        });
        let timeout_t3 = json!({
            "turnId": "t3", "laneId": "main", "ordinal": 3, "parentTurnId": "t2",
            "actor": "assistant", "kind": "reply", "status": "pending",
            "projection": {"content": ""},
        });
        let timeout_t2_c = timeout_t2.clone();
        let timeout_mock = MockStorage::start("timeout-main-context", move |req, _| {
            match req.operation.as_str() {
                "turn.context.read" => MockReply::Err("database_timeout", "storage timed out"),
                "turn.get" => match req.payload["turn_id"].as_str() {
                    Some("t2") => MockReply::Ok(timeout_t2_c.clone()),
                    _ => MockReply::Err("database_not_found", "missing turn"),
                },
                _ => MockReply::Err("database_protocol_error", "unexpected op"),
            }
        });
        let timeout_err = load_initial_messages(
            &timeout_mock.ctx().client,
            timeout_mock.ctx().owner_user_id,
            "conv-timeout",
            &timeout_t3,
            &Map::new(),
        )
        .unwrap_err();
        assert!(
            timeout_err.contains("storage timed out") || timeout_err.contains("database_timeout"),
            "transient turn.context.read failure on legacy ordinal>0 turn must fail loudly: {timeout_err}"
        );
    }

    #[test]
    fn cheap_tagged_primary_turn_keeps_quality_and_recency_first_fallback_order() {
        assert!(!fallback_prefers_cheap_fast(&Map::new()));
        let mut watchdog_cfg = Map::new();
        watchdog_cfg.insert("_routerWatchdog".into(), json!(true));
        assert!(fallback_prefers_cheap_fast(&watchdog_cfg));
        let mut bulk_cfg = Map::new();
        bulk_cfg.insert("workClass".into(), json!("bulk_free"));
        assert!(fallback_prefers_cheap_fast(&bulk_cfg));

        let doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [
                {"creator_id": "deepseek", "name": "DeepSeek"},
                {"creator_id": "google", "name": "Google"}
            ],
            "models": [
                {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214", "display_name": "DeepSeek V4.1 Flash 1214", "capabilities": ["text", "thinking", "cheap"], "context_window": 1_048_576, "quality_rank": 50.0},
                {"creator_id": "google", "model_id": "gemini-3.5-flash-lite", "display_name": "Gemini 3.5 Flash-Lite", "capabilities": ["text", "thinking"], "context_window": 1_000_000, "quality_rank": 50.0},
                {"creator_id": "google", "model_id": "gemini-4-neon", "display_name": "Gemini 4 Neon", "capabilities": ["text", "thinking"], "context_window": 1_048_576, "quality_rank": 50.0}
            ],
            "providers": [
                {"provider_id": "opencode_go", "name": "OpenCode Go", "scope": "public"},
                {"provider_id": "sub_credit_antigravity", "name": "Antigravity Credit", "scope": "public"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-oc", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa-ag", "provider_id": "sub_credit_antigravity", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c-oc", "provider_access_id": "pa-oc", "protocol": "openai_chat", "base_url": "https://opencode.ai/inference/go/openai/v1", "enabled": true, "priority": 100},
                {"connection_id": "c-ag", "provider_access_id": "pa-ag", "protocol": "openai_chat", "base_url": "https://generativelanguage.googleapis.com/v1beta/openai", "enabled": true, "priority": 100}
            ],
            "credentials": [
                {
                    "credential_id": "k-oc",
                    "provider_access_id": "pa-oc",
                    "kind": "local_identity",
                    "secret_reference": "",
                    "enabled": true,
                    "authorization": {
                        "connection_ids": ["c-oc"],
                        "models": [{"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"}]
                    }
                },
                {
                    "credential_id": "k-ag",
                    "provider_access_id": "pa-ag",
                    "kind": "local_identity",
                    "secret_reference": "",
                    "enabled": true,
                    "authorization": {
                        "connection_ids": ["c-ag"],
                        "models": [
                            {"creator_id": "google", "model_id": "gemini-3.5-flash-lite"},
                            {"creator_id": "google", "model_id": "gemini-4-neon"}
                        ]
                    }
                }
            ],
            "offerings": [
                {"offering_id": "off-ds", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"}, "capabilities": ["text", "thinking"], "context_window": 1_048_576, "enabled": true, "stale": false, "priority": 100, "actual_pricing": {"input": 0.15, "output": 0.60, "currency": "USD"}},
                {"offering_id": "off-35-lite", "provider_access_id": "pa-ag", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3.5-flash-lite"}, "capabilities": ["text", "thinking"], "context_window": 1_000_000, "enabled": true, "stale": false, "priority": 100, "actual_pricing": {"input": 0.30, "output": 2.49, "currency": "USD"}},
                {"offering_id": "off-4-neon", "provider_access_id": "pa-ag", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-4-neon"}, "capabilities": ["text", "thinking"], "context_window": 1_048_576, "enabled": true, "stale": false, "priority": 100, "actual_pricing": {"input": 3.00, "output": 15.00, "currency": "USD"}}
            ],
            "deployments": [
                {"deployment_id": "d-ds", "offering_id": "off-ds", "connection_id": "c-oc", "wire_model_id": "deepseek-v4.1-flash", "priority": 100, "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-35-lite", "offering_id": "off-35-lite", "connection_id": "c-ag", "wire_model_id": "models/gemini-3.5-flash-lite", "priority": 100, "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-4-neon", "offering_id": "off-4-neon", "connection_id": "c-ag", "wire_model_id": "models/gemini-4-neon", "priority": 100, "identity_confidence": "high", "probe_status": "passed"}
            ]
        });
        let doc_c = doc.clone();
        let mock = MockStorage::start("cheap-primary-fallback-order", move |req, _| {
            match req.operation.as_str() {
                "model_routing.get" => MockReply::Ok(json!({ "revision": 1, "document": doc_c })),
                "record.get" => MockReply::Err("database_not_found", "not found"),
                _ => MockReply::Ok(json!({})),
            }
        });

        let (_, normal_route_ctx) = build_provider_with_routing_store(
            mock.ctx(),
            &Map::new(),
            "deepseek-v4.1-flash-1214",
            None,
            "coordinator-test",
            "att-normal",
            None,
        )
        .expect("build normal provider");
        assert_eq!(
            normal_route_ctx.fallback_models,
            vec![
                "gemini-4-neon".to_owned(),
                "gemini-3.5-flash-lite".to_owned()
            ],
            "normal/coordinator turn on a cheap-tagged primary must rank newer frontier model ahead of legacy flash-lite"
        );

        let (_, bulk_route_ctx) = build_provider_with_routing_store(
            mock.ctx(),
            &bulk_cfg,
            "deepseek-v4.1-flash-1214",
            None,
            "worker-bulk-test",
            "att-bulk",
            None,
        )
        .expect("build bulk provider");
        assert_eq!(
            bulk_route_ctx.fallback_models,
            vec![
                "gemini-3.5-flash-lite".to_owned(),
                "gemini-4-neon".to_owned()
            ],
            "explicit bulk_free workload must retain cheapest-first fallback ordering"
        );
    }

    #[test]
    fn image_turn_excludes_text_only_explicit_and_catalog_fallback_models() {
        let mut img_cfg = Map::new();
        img_cfg.insert("hasImages".into(), json!(true));
        assert_eq!(
            required_turn_media_capabilities(&img_cfg),
            vec!["text".to_owned(), "vision".to_owned()]
        );
        assert!(capabilities_satisfy_required(
            &["text".into(), "vision".into()],
            &["text".into(), "vision".into()]
        ));
        assert!(!capabilities_satisfy_required(
            &["text".into(), "thinking".into()],
            &["text".into(), "vision".into()]
        ));
        assert!(!capabilities_satisfy_required(
            &[],
            &["text".into(), "vision".into()]
        ));

        let doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [
                {"creator_id": "openai", "name": "OpenAI"},
                {"creator_id": "deepseek", "name": "DeepSeek"},
                {"creator_id": "google", "name": "Google"}
            ],
            "models": [
                {"creator_id": "openai", "model_id": "gpt-6.3-astra", "display_name": "GPT-6.3 Astra", "capabilities": ["text", "thinking", "vision"], "context_window": 400_000, "quality_rank": 10.0, "release_date": "2026-10-01"},
                {"creator_id": "deepseek", "model_id": "text-only-default-fb", "display_name": "Text Only FB", "capabilities": ["text", "thinking"], "context_window": 256_000, "quality_rank": 20.0, "release_date": "2026-12-01"},
                {"creator_id": "google", "model_id": "vision-capable-fb", "display_name": "Vision FB", "capabilities": ["text", "thinking", "vision"], "context_window": 1_000_000, "quality_rank": 30.0, "release_date": "2026-11-01"}
            ],
            "providers": [
                {"provider_id": "sub_credit_codex", "name": "OpenAI", "scope": "public"},
                {"provider_id": "opencode_go", "name": "OpenCode Go", "scope": "public"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-oai", "provider_id": "sub_credit_codex", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa-oc", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c-oai", "provider_access_id": "pa-oai", "protocol": "openai_responses", "base_url": "https://api.openai.com/v1", "enabled": true, "priority": 100},
                {"connection_id": "c-oc", "provider_access_id": "pa-oc", "protocol": "openai_chat", "base_url": "https://opencode.ai/zen/go/v1", "enabled": true, "priority": 100}
            ],
            "credentials": [
                {
                    "credential_id": "k-oai",
                    "provider_access_id": "pa-oai",
                    "kind": "local_identity",
                    "secret_reference": "",
                    "enabled": true,
                    "authorization": {
                        "connection_ids": ["c-oai"],
                        "models": [{"creator_id": "openai", "model_id": "gpt-6.3-astra"}]
                    }
                },
                {
                    "credential_id": "k-oc",
                    "provider_access_id": "pa-oc",
                    "kind": "local_identity",
                    "secret_reference": "",
                    "enabled": true,
                    "authorization": {
                        "connection_ids": ["c-oc"],
                        "models": [
                            {"creator_id": "deepseek", "model_id": "text-only-default-fb"},
                            {"creator_id": "google", "model_id": "vision-capable-fb"}
                        ]
                    }
                }
            ],
            "offerings": [
                {"offering_id": "off-oai", "provider_access_id": "pa-oai", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6.3-astra"}, "capabilities": ["text", "thinking", "vision"], "context_window": 400_000, "enabled": true, "stale": false, "priority": 100},
                {"offering_id": "off-text", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "text-only-default-fb"}, "capabilities": ["text", "thinking"], "context_window": 256_000, "enabled": true, "stale": false, "priority": 100},
                {"offering_id": "off-vis", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "vision-capable-fb"}, "capabilities": ["text", "thinking", "vision"], "context_window": 1_000_000, "enabled": true, "stale": false, "priority": 100}
            ],
            "deployments": [
                {"deployment_id": "d-oai", "offering_id": "off-oai", "connection_id": "c-oai", "wire_model_id": "gpt-6.3-astra", "priority": 100, "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-text", "offering_id": "off-text", "connection_id": "c-oc", "wire_model_id": "text-only-default-fb", "priority": 100, "identity_confidence": "high", "probe_status": "passed"},
                {"deployment_id": "d-vis", "offering_id": "off-vis", "connection_id": "c-oc", "wire_model_id": "vision-capable-fb", "priority": 100, "identity_confidence": "high", "probe_status": "passed"}
            ]
        });
        let doc_c = doc.clone();
        let mock = MockStorage::start("vision-fallback-filtering", move |req, _| {
            match req.operation.as_str() {
                "model_routing.get" => MockReply::Ok(json!({ "revision": 1, "document": doc_c })),
                "record.get" => MockReply::Err("database_not_found", "not found"),
                _ => MockReply::Ok(json!({})),
            }
        });

        let (_, vision_ctx) = build_provider_with_routing_store(
            mock.ctx(),
            &img_cfg,
            "gpt-6.3-astra",
            Some("text-only-default-fb"),
            "conv-vision-fb",
            "att-vision-fb",
            None,
        )
        .expect("build provider for vision turn");
        assert_eq!(
            vision_ctx.fallback_models,
            vec!["vision-capable-fb".to_owned()],
            "image turn must exclude text-only explicit fallback_model and catalog candidates"
        );
    }

    #[test]
    fn sanitize_successor_config_strips_engine_synthesized_tool_surface_only() {
        // Engine-synthesized surface (injected during execution) must be stripped
        // so restart successors re-run `resolve_turn_tool_surface_filtered`.
        let poisoned = json!({
            "model": "gpt-6.3-astra",
            "chatMode": "chat",
            "tools": [{"type": "function", "function": {"name": "read_file"}}],
            "_tool_wire_catalog": [{"type": "function", "function": {"name": "read_file"}}],
            "_executable_tool_catalog": [],
            "_tool_search_mode": "local",
            "_tool_discovery_policy_by_name": {"read_file": "eager"},
            "_programmatic_tool_calling": "auto",
            "_force_local_programmatic": true
        });
        let cleaned = sanitize_successor_config(poisoned.as_object().unwrap());
        let obj = cleaned.as_object().unwrap();
        assert_eq!(obj.get("model"), Some(&json!("gpt-6.3-astra")));
        assert!(obj.get("tools").is_none());
        assert!(obj.get("_tool_wire_catalog").is_none());
        assert!(obj.get("_executable_tool_catalog").is_none());
        assert!(obj.get("_tool_search_mode").is_none());

        // Genuine caller-supplied `tools` (without engine markers) stays intact.
        let caller = json!({
            "model": "gpt-6.3-astra",
            "tools": [{"type": "function", "function": {"name": "custom_api_tool"}}]
        });
        let kept = sanitize_successor_config(caller.as_object().unwrap());
        assert!(kept.get("tools").is_some());
    }

    #[test]
    fn unsolicited_failover_ceiling_blocks_worker_and_watchdog_flagship_escalation() {
        let doc = json!({
            "contract_version": crate::engine::provider_routing::MODEL_ROUTING_CONTRACT_VERSION,
            "revision": 1,
            "creators": [
                {"creator_id": "deepseek", "name": "DeepSeek"},
                {"creator_id": "moonshot", "name": "Moonshot"},
                {"creator_id": "openai", "name": "OpenAI"}
            ],
            "models": [
                {
                    "creator_id": "deepseek",
                    "model_id": "deepseek-v4.1-flash-1214",
                    "capabilities": ["text", "cheap"],
                    "list_pricing": {"input_per_million": 0.15, "output_per_million": 0.6}
                },
                {
                    "creator_id": "moonshot",
                    "model_id": "kimi-k3.2-flash",
                    "capabilities": ["text", "cheap"],
                    "list_pricing": {"input_per_million": 0.3, "output_per_million": 1.2}
                },
                {
                    "creator_id": "openai",
                    "model_id": "gpt-6.3-astra",
                    "capabilities": ["text", "thinking"],
                    "list_pricing": {"input_per_million": 8.0, "output_per_million": 40.0}
                }
            ],
            "providers": [
                {"provider_id": "opencode_go", "name": "OpenCode Go", "enabled": true},
                {"provider_id": "oauth_codex", "name": "Codex", "enabled": true}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-og", "provider_id": "opencode_go", "enabled": true},
                {"provider_access_id": "pa-cx", "provider_id": "oauth_codex", "enabled": true}
            ],
            "connections": [],
            "credentials": [],
            "offerings": [],
            "deployments": []
        });
        let compiled = tofu_model_routing::selection::CompiledAuthority::from_normalized(doc)
            .expect("compile");

        // Flagship subscription offering with `$0` actual_pricing override.
        let codex_offering = json!({
            "actual_pricing": {"input_per_million": 0.0, "output_per_million": 0.0},
            "capabilities": ["text", "thinking"]
        });
        let astra_model = json!({
            "model_id": "gpt-6.3-astra",
            "capabilities": ["text", "thinking"],
            "list_pricing": {"input_per_million": 8.0, "output_per_million": 40.0}
        });
        let kimi_offering = json!({
            "actual_pricing": {"input_per_million": 0.0, "output_per_million": 0.0},
            "capabilities": ["text", "cheap"]
        });
        let kimi_model = json!({
            "model_id": "kimi-k3.2-flash",
            "capabilities": ["text", "cheap"],
            "list_pricing": {"input_per_million": 0.3, "output_per_million": 1.2}
        });

        // 1. Delegated worker (`task_worker_l2`, coding_impl) refuses flagship escalation
        //    even when `oauth_codex` advertises `$0` actual_pricing, while admitting cheap peers.
        let worker_cfg = json!({
            "sessionRole": "task_worker_l2",
            "workClass": "coding_impl",
            "_delegatedWorkerScope": {"project_path": "/tmp/p"}
        });
        let worker_ceiling = UnsolicitedFailoverCeiling::resolve(
            worker_cfg.as_object().unwrap(),
            &compiled,
            "deepseek-v4.1-flash-1214",
            Some("deepseek"),
        )
        .expect("delegated non-deep worker must carry a failover ceiling");
        assert!(
            !worker_ceiling.admits_candidate(
                "gpt-6.3-astra",
                "oauth_codex",
                "responses",
                codex_offering.as_object(),
                astra_model.as_object(),
                &["text".into(), "thinking".into()],
            ),
            "delegated cheap worker must NEVER silently escalate to $0-subscription gpt-6.3-astra"
        );
        assert!(worker_ceiling.admits_candidate(
            "kimi-k3.2-flash",
            "opencode_go",
            "openai",
            kimi_offering.as_object(),
            kimi_model.as_object(),
            &["text".into(), "cheap".into()],
        ));

        // 2. Watchdog refuses flagship escalation and admits cheap peers.
        let wd_cfg = json!({"sessionRole": "watchdog"});
        let wd_ceiling = UnsolicitedFailoverCeiling::resolve(
            wd_cfg.as_object().unwrap(),
            &compiled,
            "deepseek-v4.1-flash-1214",
            Some("deepseek"),
        )
        .expect("watchdog must carry a failover ceiling");
        assert!(!wd_ceiling.admits_candidate(
            "gpt-6.3-astra",
            "oauth_codex",
            "responses",
            codex_offering.as_object(),
            astra_model.as_object(),
            &["text".into(), "thinking".into()],
        ));
        assert!(wd_ceiling.admits_candidate(
            "kimi-k3.2-flash",
            "opencode_go",
            "openai",
            kimi_offering.as_object(),
            kimi_model.as_object(),
            &["text".into(), "cheap".into()],
        ));

        // 3. `local_private` only admits local-hosted endpoints.
        let priv_cfg = json!({"workClass": "local_private"});
        let priv_ceiling = UnsolicitedFailoverCeiling::resolve(
            priv_cfg.as_object().unwrap(),
            &compiled,
            "qwen2.5-7b-instruct",
            None,
        )
        .expect("local_private must carry a failover ceiling");
        assert!(!priv_ceiling.admits_candidate(
            "kimi-k3.2-flash",
            "opencode_go",
            "openai",
            kimi_offering.as_object(),
            kimi_model.as_object(),
            &["text".into(), "cheap".into()],
        ));
        assert!(priv_ceiling.admits_candidate(
            "qwen2.5-14b-instruct",
            "auto_ollama",
            "openai",
            None,
            None,
            &["text".into()],
        ));

        // 4. Interactive chat, Coordinator, and explicit `deep_reasoning` worker stay unrestricted.
        for cfg in [
            json!({"chatMode": "chat"}),
            json!({"sessionRole": "project_coordinator_l1"}),
            json!({
                "sessionRole": "task_worker_l2",
                "workClass": "deep_reasoning",
                "_delegatedWorkerScope": {"project_path": "/tmp/p"}
            }),
        ] {
            assert!(
                UnsolicitedFailoverCeiling::resolve(
                    cfg.as_object().unwrap(),
                    &compiled,
                    "deepseek-v4.1-flash-1214",
                    Some("deepseek"),
                )
                .is_none(),
                "unexpected ceiling for {cfg}"
            );
        }
    }
}
