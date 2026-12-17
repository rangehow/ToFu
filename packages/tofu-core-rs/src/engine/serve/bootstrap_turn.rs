//! ServeContext and Turn bootstrap: checkpoint adoption, initial messages, provider construction, and crash recovery.

use super::*;

pub(super) struct ServeContext {
    pub(super) client: Arc<StorageV2Client>,
    pub(super) owner_user_id: u64,
    pub(super) data_root: PathBuf,
    pub(super) provider_base_url: Option<String>,
    pub(super) research_harvest_available: bool,
    pub(super) native_swarm: bool,
    pub(super) automation_execution: bool,
    pub(super) coordinator_report_available: bool,
    pub(super) trading_replay: Option<trading_replay::Runner>,
    pub(super) coordinator_board_available: bool,
    pub(super) coordinator_deadline_available: bool,
    pub(super) coordinator_report_files_available: bool,
    pub(super) device_wait_available: bool,
    pub(super) device_wait_selector_available: bool,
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
                        cloned.max_tokens = cloned.max_tokens.min(2048);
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
                .with_oauth_manager(Arc::clone(&self.oauth_manager));
                let resolved_cheap = if let Some(explicit) = self.explicit_model.as_deref() {
                    let lookup = RouteLookup {
                        tenant_id: tenant.clone(),
                        ..RouteLookup::for_model(self.owner_user_id, explicit)
                    };
                    resolver
                        .resolve_all(&lookup)
                        .ok()
                        .filter(|routes| !routes.is_empty())
                        .map(|routes| (explicit.to_owned(), routes))
                } else {
                    resolver
                        .resolve_cheap_compaction_routes_vs_main(
                            self.owner_user_id,
                            &tenant,
                            Some(&self.model),
                        )
                        .ok()
                        .flatten()
                };
                let (summary_model, targets) = if let Some((cheap_model, routes)) = resolved_cheap {
                    let targets = routes
                        .into_iter()
                        .map(|route| {
                            let cap = route.max_output_tokens.unwrap_or(2048).min(2048);
                            WireEndpointTarget::from_resolved(route, cap)
                        })
                        .collect::<Vec<_>>();
                    (cheap_model, targets)
                } else if !self.fallback_targets.is_empty() {
                    (self.model.clone(), self.fallback_targets.clone())
                } else {
                    return None;
                };
                let summary_provider = Arc::new(ResilientStreamingProvider {
                    routes: HashMap::from([(summary_model.clone(), targets)]),
                    transport: Arc::clone(&self.transport),
                    retry: RetryBackoffConfig {
                        max_retries_per_endpoint: 0,
                        max_total_attempts: 1,
                        ..RetryBackoffConfig::default()
                    },
                    temperature: None,
                    tools: None,
                    // Background L2/L3 JSON sealing never enables reasoning/thinking and
                    // uses an isolated compaction lineage so it never thrashes the main
                    // conversation's KV prompt-cache affinity.
                    reasoning: None,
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
                });
                let owner = self.owner_user_id;
                let usage_client = Arc::clone(&self.client);
                let usage_conv = self.lineage.clone();
                let usage_task = self.trace_id.clone();
                let summarizer = ProviderCompactionSummarizer::new(summary_provider, summary_model)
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
                        let _ = usage_client.command(
                            "record.put",
                            put_payload.as_object(),
                            Some(&cmd_id),
                            None,
                        );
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

fn locate_source_checkpoint_archive(
    client: &StorageV2Client,
    owner_user_id: u64,
    conversation_id: &str,
    turn_id: &str,
    source_attempt_id: &str,
    attempt_config: &Map<String, Value>,
) -> Option<String> {
    // 1. Explicit archive ID in successor config, if supplied.
    for key in ["checkpointArchiveId", "_checkpointArchiveId"] {
        if let Some(id) = attempt_config
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Some(id.to_owned());
        }
    }
    // 2. Deterministic convention `ckpt-{source_attempt_id}`.
    let default_id = format!("ckpt-{source_attempt_id}");
    if let Ok(archive) =
        read_checkpoint_archive(client, owner_user_id, conversation_id, &default_id)
    {
        if archive
            .get("archive")
            .and_then(|a| a.get("resultStatus"))
            .and_then(Value::as_str)
            == Some("completed")
        {
            return Some(default_id);
        }
    }
    // 3. Fallback scan of completed checkpoints for `(turn_id, source_attempt_id)`.
    let listed = list_compaction_archives(client, owner_user_id, conversation_id).ok()?;
    let rows = listed.as_array()?;
    rows.iter().rev().find_map(|row| {
        let receipt = row.get("receipt")?;
        let ok = row.get("resultStatus").and_then(Value::as_str) == Some("completed")
            && receipt.get("turnId").and_then(Value::as_str) == Some(turn_id)
            && receipt.get("attemptId").and_then(Value::as_str) == Some(source_attempt_id)
            && receipt.get("trigger").and_then(Value::as_str) == Some("checkpoint");
        ok.then(|| {
            row.get("id")
                .or_else(|| row.get("archiveId"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .flatten()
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

/// (`discard=true`), a fallback/retry reset, a failed trailing round and
/// a crash-truncated round all still refuse.
fn attended_checkpoint_usage_checked(
    events: &[Value],
) -> Result<TurnUsageTotals, AttendedUsageRefusal> {
    let mut usage = TurnUsageTotals::default();
    let mut pending = None;
    for row in events {
        let event = row.get("event").unwrap_or(row);
        match event["type"].as_str() {
            Some("round_start") => {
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
            }
            Some("round_usage") => {
                let round = pending
                    .take()
                    .ok_or(AttendedUsageRefusal::UnexpectedUsageReceipt)?;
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
                if event["reason"] == "aborted"
                    && pending
                        .is_some_and(|round| event["roundNum"].as_u64() == Some(u64::from(round)))
                {
                    pending = None;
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
    if let Some(round) = pending {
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
    let Some(guidance) = &checkpoint.guidance else {
        return attended_checkpoint_usage(&checkpoint.source_events);
    };
    let event = &guidance.paid_usage;
    let mut usage = TurnUsageTotals::default();
    usage.record_round(1, event["model"].as_str()?, "R1", &event["usage"]);
    usage.estimated_cost_usd = event["usage"]["estimated_cost_usd"].as_f64()?;
    Some(usage)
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
    let mut prefetched: HashMap<String, Value> = HashMap::new();
    if turn.get("laneId").and_then(Value::as_str) == Some("main") {
        if let Some(target_turn_id) = turn
            .get("turnId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let mut after_turn_id: Option<String> = None;
            let mut visited_pages = HashSet::new();
            loop {
                let mut payload = json!({
                    "user_id": owner_user_id,
                    "conversation_id": conversation_id,
                    "turn_id": target_turn_id,
                    "replay": false,
                });
                if let Some(cursor_id) = &after_turn_id {
                    payload["after_turn_id"] = json!(cursor_id);
                }
                let Ok(context) =
                    client.query("turn.context.read", payload.as_object(), None, None)
                else {
                    prefetched.clear();
                    break;
                };
                if context.get("supported") != Some(&Value::Bool(true)) {
                    prefetched.clear();
                    break;
                }
                if let Some(rows) = context.get("turns").and_then(Value::as_array) {
                    for row in rows {
                        // Paged turns arrive as {"pagedTurn": head} and must fall back
                        // to full turn.get so attachments/content are never truncated.
                        if row.get("pagedTurn").is_some() {
                            continue;
                        }
                        if let Some(id) = row.get("turnId").and_then(Value::as_str) {
                            prefetched.insert(id.to_owned(), row.clone());
                        }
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
                    _ => break,
                }
            }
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
    let submitted_parent = cursor.clone();
    let mut steps = 0usize;
    while let Some(parent_id) = cursor {
        if steps >= MAX_HISTORY_CHAIN_STEPS
            || chain.len() >= MAX_HISTORY_CHAIN_STEPS
            || !visited.insert(parent_id.clone())
        {
            break;
        }
        steps += 1;
        let parent = match prefetched.remove(&parent_id) {
            Some(row) => row,
            None => read_turn_record(client, owner_user_id, conversation_id, &parent_id).map_err(
                |err| format!("failed reading parent turn {parent_id}: {}", err.message),
            )?,
        };
        cursor = parent
            .get("parentTurnId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        if tofu_contracts::coordinator_report::is_report_turn(&parent) {
            continue;
        }
        let actor = parent.get("actor").and_then(Value::as_str).unwrap_or("");
        let projection = parent["projection"].as_object();
        let content = projection
            .and_then(|p| p.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut formatted = content.to_owned();
        if actor == "human" && parent["kind"] == "plan_execution" {
            let handoff = &parent["projection"]["planExecution"];
            formatted = tofu_core_utils::turn_contracts::plan_execution_model_prompt(handoff)
                .map_err(|error| error.to_string())?;
            if submitted_parent.as_deref() == Some(parent_id.as_str())
                && handoff["contextMode"] == "fresh"
            {
                cursor = None;
            }
        } else if actor == "human" {
            if let Some(intent_doc) = projection
                .and_then(|p| p.get("turnIntent"))
                .filter(|v| v.is_object())
            {
                formatted =
                    tofu_core_utils::turn_intent::turn_intent_model_prompt(intent_doc, content)
                        .map_err(|error| error.to_string())?;
            }
        }
        let mut images = Vec::new();
        let mut videos = Vec::new();
        if let Some(projection) = projection.filter(|_| actor == "human") {
            use tofu_tasks::message_builder::{
                format_conversation_references, format_reply_quotes,
            };
            if !formatted.is_empty() {
                formatted = format_reply_quotes(projection, &formatted);
            }
            let ids = projection
                .get("convRefs")
                .and_then(Value::as_array)
                .filter(|ids| !ids.is_empty());
            if ids.is_some()
                && !load_references
                && submitted_parent.as_deref() == Some(parent_id.as_str())
            {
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
                        None if submitted_parent.as_deref() == Some(parent_id.as_str()) => {
                            return Err("A submitted conversation reference is no longer available".into());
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
                        None if submitted_parent.as_deref() == Some(parent_id.as_str()) => {
                            return Err(
                                "A submitted document attachment is no longer available".into()
                            );
                        }
                        None => formatted
                            .push_str("A previously attached document is no longer available."),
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
        if !formatted.is_empty() || !images.is_empty() || !videos.is_empty() {
            let role = if matches!(actor, "assistant" | "planner") {
                Role::Assistant
            } else {
                Role::User
            };
            let mut message = Message::text(role, formatted);
            message.images = images;
            message.videos = videos;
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
    let mut clean = Map::new();
    for (key, value) in source_config {
        if key == WORKER_EXECUTION_CONFIG_KEY || key == "_resumeSource" {
            continue;
        }
        clean.insert(key.clone(), value.clone());
    }
    Value::Object(clean)
}

pub(super) fn build_lookup_from_config(
    owner_user_id: u64,
    attempt_config: &Map<String, Value>,
    model: &str,
) -> RouteLookup {
    let mut lookup = RouteLookup::for_model(owner_user_id, model);
    let model_ref = attempt_config.get("modelRef").and_then(Value::as_object);
    if let Some(creator) = attempt_config
        .get("creatorId")
        .or_else(|| attempt_config.get("creator_id"))
        .or_else(|| model_ref.and_then(|r| r.get("creator_id").or_else(|| r.get("creatorId"))))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        lookup.creator_id = Some(creator.to_owned());
    }
    if let Some(preferred) = attempt_config
        .get("preferredProviderId")
        .or_else(|| attempt_config.get("providerId"))
        .or_else(|| {
            attempt_config
                .get("routing")
                .and_then(|r| r.get("preferred_provider_id"))
        })
        .or_else(|| model_ref.and_then(|r| r.get("provider_id").or_else(|| r.get("providerId"))))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        lookup.preferred_provider_id = Some(preferred.to_owned());
    }
    if let Some(offering) = attempt_config
        .get("offeringId")
        .or_else(|| attempt_config.get("offering_id"))
        .or_else(|| model_ref.and_then(|r| r.get("offering_id").or_else(|| r.get("offeringId"))))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        lookup.offering_id = Some(offering.to_owned());
    }
    if let Some(deployment) = attempt_config
        .get("deploymentId")
        .or_else(|| attempt_config.get("deployment_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        lookup.deployment_id = Some(deployment.to_owned());
    }
    lookup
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

#[derive(Default)]
pub(super) struct ResidentRouteContext {
    pub(super) window: Option<u64>,
    pub(super) scheduled_quote: Option<scheduled_compaction::Quote>,
    pub(super) model_routing_authority: Option<Value>,
    pub(super) fallback_models: Vec<String>,
    pub(super) model_providers: HashMap<String, Vec<String>>,
    pub(super) model_capabilities: HashMap<String, Vec<String>>,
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

pub(super) fn build_provider_with_routing_store(
    ctx: &ServeContext,
    attempt_config: &Map<String, Value>,
    model: &str,
    fallback_model: Option<&str>,
    conversation_id: &str,
    attempt_id: &str,
    routing_store: Option<Arc<CachedModelRoutingStore<Arc<StorageV2Client>>>>,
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
    let mut context = ResidentRouteContext::default();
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
            SecretKeySource::ConfigDir(config_dir),
        )
        .with_oauth_manager(Arc::clone(&ctx.oauth_manager));
        let primary_lookup = build_lookup_from_config(ctx.owner_user_id, attempt_config, model);
        let mut resolved_list = resolver
            .resolve_all(&primary_lookup)
            .map_err(|err| format!("storage provider route failed for {model:?}: {err}"))?;
        context.model_routing_authority =
            cached_store.cached_authority(ctx.owner_user_id, &primary_lookup.tenant_id);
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
        routes.insert(model.to_owned(), primary_targets);
        // Hydrate durable SupplyHealthLedger quota resets AND live in-memory
        // credential cooldowns into the circuit breaker and `routing_health`,
        // keeping sibling OAuth accounts sharing one `credential_id` isolated.
        let supply_ledger = if ctx.owner_user_id > 0 {
            super::super::tools::resource_brief::load_supply_health(&ctx.client, ctx.owner_user_id)
        } else {
            tofu_resource_fabric::supply::SupplyHealthLedger::default()
        };
        let now_ms = ctx.circuit_breaker.now_ms();
        let now_s = (now_ms as f64) / 1000.0;
        let mut routing_health = tofu_model_routing::health::HealthTable::new(1024, 3600.0);
        for (supply_id, rec) in &supply_ledger.entries {
            if rec.status == tofu_resource_fabric::supply::SupplyHealthStatus::Exhausted {
                if let Some(until_ms) = rec.cooled_until_ms.and_then(|ms| u64::try_from(ms).ok()) {
                    if until_ms > now_ms && supply_id.starts_with("cred:") {
                        let detail = rec.detail.as_deref().unwrap_or("");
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
            // Resolve and filter explicit `fallback_model` only after hydrating
            // `SupplyHealthLedger` into `ctx.circuit_breaker` so exhausted targets
            // are dropped and do not shrink `context.window`.
            if let Some(fb) = fallback_model.filter(|s| !s.is_empty() && *s != model) {
                let fb_lookup = RouteLookup::for_model(ctx.owner_user_id, fb);
                if let Ok(fb_list) = resolver.resolve_all(&fb_lookup) {
                    let admissible: Vec<(WireEndpointTarget, Option<u64>)> = fb_list
                        .into_iter()
                        .filter_map(|fb_resolved| {
                            let window = fb_resolved.context_window.filter(|w| *w > 0);
                            let target =
                                WireEndpointTarget::from_resolved(fb_resolved, default_max_tokens);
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
                        context.window = context.window.zip(fb_window).map(|(a, b)| a.min(b));
                        let mut fb_targets: Vec<WireEndpointTarget> =
                            admissible.into_iter().map(|(target, _)| target).collect();
                        if !primary_provider_id.is_empty() {
                            fb_targets
                                .sort_by_key(|t| usize::from(t.provider_id == primary_provider_id));
                        }
                        routes.insert(fb.to_owned(), fb_targets);
                        context.fallback_models.push(fb.to_owned());
                    }
                }
            }
            if let Some(ref authority_doc) = context.model_routing_authority {
                if let Ok(compiled_auth) =
                    tofu_model_routing::selection::CompiledAuthority::from_normalized(
                        authority_doc.clone(),
                    )
                {
                    let primary_ref = compiled_auth
                        .models
                        .keys()
                        .find(|mref| {
                            mref.model_id == model
                                && primary_lookup
                                    .creator_id
                                    .as_deref()
                                    .is_none_or(|c| c == mref.creator_id)
                        })
                        .cloned();
                    let primary_is_cheap = primary_ref
                        .as_ref()
                        .and_then(|mref| compiled_auth.models.get(mref))
                        .and_then(|m| m.get("capabilities"))
                        .and_then(Value::as_array)
                        .is_some_and(|caps| caps.iter().any(|c| c.as_str() == Some("cheap")))
                        || attempt_config
                            .get("_routerWatchdog")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                        || attempt_config
                            .get("workClass")
                            .or_else(|| attempt_config.get("work_class"))
                            .and_then(Value::as_str)
                            .is_some_and(|wc| wc.eq_ignore_ascii_case("bulk_free"));
                    let failed_sel = tofu_model_routing::domain::NativeModelSelection {
                        model: primary_ref.clone(),
                        provider_offering: None,
                        preferred_provider_id: primary_provider_id.clone(),
                    };
                    let mut required_capabilities = vec!["text".to_owned()];
                    if let Some(raw_msgs) = attempt_config.get("messages").and_then(Value::as_array)
                    {
                        let has_img = raw_msgs.iter().any(|m| {
                            !m.get("_isMeta").and_then(Value::as_bool).unwrap_or(false)
                                && (m
                                    .get("images")
                                    .and_then(Value::as_array)
                                    .is_some_and(|a| !a.is_empty())
                                    || m.get("_ownedImageRefs")
                                        .and_then(Value::as_array)
                                        .is_some_and(|a| !a.is_empty()))
                        });
                        if has_img {
                            required_capabilities.push("vision".to_owned());
                        }
                        let has_vid = raw_msgs.iter().any(|m| {
                            !m.get("_isMeta").and_then(Value::as_bool).unwrap_or(false)
                                && (m
                                    .get("videos")
                                    .and_then(Value::as_array)
                                    .is_some_and(|a| !a.is_empty())
                                    || m.get("_ownedVideoRefs")
                                        .and_then(Value::as_array)
                                        .is_some_and(|a| !a.is_empty()))
                        });
                        if has_vid {
                            required_capabilities.push("video".to_owned());
                        }
                    }
                    let opts = tofu_model_routing::traversal::CompileOptions {
                        required_capabilities,
                        now: now_s,
                        ..Default::default()
                    };
                    if let Ok(ranked) =
                        tofu_model_routing::traversal::compile_cost_optimal_fallbacks(
                            &compiled_auth,
                            &failed_sel,
                            &opts,
                            Some(&mut routing_health),
                            &[],
                            primary_is_cheap,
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
                        let mut seen_models: std::collections::HashSet<String> =
                            std::collections::HashSet::new();
                        seen_models.insert(model.to_owned());
                        for existing in &context.fallback_models {
                            seen_models.insert(existing.clone());
                        }
                        for cand in ranked {
                            let proto = cand
                                .connection
                                .get("protocol")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if super::super::provider_routing::ProviderDialect::parse(proto)
                                .is_none()
                            {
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
                            let cand_caps: Vec<String> = cand_model_obj
                                .get("capabilities")
                                .and_then(Value::as_array)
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
                            if !seen_models.insert(cand_model_id.to_owned()) {
                                continue;
                            }
                            let mut fb_lookup =
                                RouteLookup::for_model(ctx.owner_user_id, cand_model_id);
                            if let Some(cid) = cand_model_obj
                                .get("creator_id")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                fb_lookup.creator_id = Some(cid.to_owned());
                            }
                            if let Ok(fb_list) = resolver.resolve_all(&fb_lookup) {
                                let mut fb_targets: Vec<WireEndpointTarget> = fb_list
                                    .into_iter()
                                    .map(|fb_resolved| {
                                        let mut target = WireEndpointTarget::from_resolved(
                                            fb_resolved,
                                            default_max_tokens,
                                        );
                                        if let Some(max_t) = config_max {
                                            target.max_tokens = max_t;
                                        }
                                        target
                                    })
                                    .filter(|t| {
                                        ctx.circuit_breaker
                                            .state_for_target_for_owner(ctx.owner_user_id, t)
                                            != super::super::provider_wire::CircuitState::Open
                                    })
                                    .collect();
                                if !primary_provider_id.is_empty() {
                                    fb_targets.sort_by_key(|t| {
                                        usize::from(t.provider_id == primary_provider_id)
                                    });
                                }
                                if !fb_targets.is_empty() {
                                    if !cand_caps.is_empty() {
                                        context
                                            .model_capabilities
                                            .insert(cand_model_id.to_owned(), cand_caps);
                                    }
                                    routes.insert(cand_model_id.to_owned(), fb_targets);
                                    context.fallback_models.push(cand_model_id.to_owned());
                                }
                            }
                        }
                    }
                    // Record capabilities for explicit `fallback_model` and primary
                    // when not already captured above.
                    for mname in std::iter::once(model.to_owned())
                        .chain(context.fallback_models.iter().cloned())
                    {
                        if context.model_capabilities.contains_key(&mname) {
                            continue;
                        }
                        if let Some(caps) = compiled_auth
                            .models
                            .iter()
                            .find(|(mref, _)| mref.model_id == mname)
                            .and_then(|(_, m)| m.get("capabilities"))
                            .and_then(Value::as_array)
                        {
                            let list: Vec<String> = caps
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect();
                            if !list.is_empty() {
                                context.model_capabilities.insert(mname, list);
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
        }
        if !providers.is_empty() {
            context.model_providers.insert(mname.clone(), providers);
        }
    }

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

/// Handle takeover of an already-entered `running` attempt whose owning process
/// died (e.g., `SIGKILL` followed by lease takeover / storage epoch rotation).
/// Fails closed if the recorded source PID is still alive.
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

    // Fail closed if the original worker execution witness names a live PID.
    if let Some(recorded_pid) = config_map
        .get(WORKER_EXECUTION_CONFIG_KEY)
        .and_then(|w| w.get("process"))
        .and_then(|p| p.get("pid"))
        .and_then(Value::as_u64)
        .and_then(|p| u32::try_from(p).ok())
    {
        if recorded_pid != std::process::id() {
            if let Err(err) = verify_process_dead(recorded_pid) {
                eprintln!(
                    "tofu-engine serve: refusing takeover of live source attempt {attempt_id}: {err}"
                );
                return;
            }
        }
    }

    let now = now_unix_ms();
    let retired = match retire_dead_source_attempt(
        &ctx.client,
        &RetireSourceRequest {
            owner_user_id: ctx.owner_user_id,
            conversation_id: conversation_id.to_owned(),
            turn_id: turn_id.to_owned(),
            source_attempt_id: attempt_id.to_owned(),
            proof: DeadProcessProof::WorkerTakeoverClaim(claim.clone()),
            cause: "server_restart".into(),
            now_ms: now,
            command_id: format!("retire-takeover:{attempt_id}:{}", claim.fencing_token),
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
    // A second recovery of an explicit checkpoint Continue would need the
    // paid lineage of more than one source Attempt. A bounded execution also
    // needs its original usage and deadline; retain the interrupted head.
    if worker_cancellation_requested(&closed)
        || ctx.shutdown.load(Ordering::SeqCst)
        || is_attended_checkpoint_recovery(attempt, &config_map)
    {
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

    match try_dispatch_restart_successor(
        ctx,
        &retired.conversation_id,
        &retired.turn_id,
        attempt_id,
        Some(retired.projection_revision),
        &config_map,
    ) {
        Some(successor_attempt_id) => {
            if let Some(worker_scope) = config_map
                .get(super::super::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY)
            {
                super::super::tools::coordination_runtime::record_delegated_worker_restart_handoff(
                    &ctx.client,
                    ctx.owner_user_id,
                    worker_scope,
                    attempt_id,
                    &successor_attempt_id,
                );
            }
        }
        None => {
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
                    Some("restarted"),
                    &ctx.data_root,
                    None,
                );
            }
            super::execute_job::drain_next_queued_turn(ctx, conversation_id, &config_map);
        }
    }
}

/// Shared eligibility + creation + dispatch helper for resuming a
/// restart-interrupted Attempt (`recover_crashed_running_attempt` and
/// `PLANNED_RESTART` seamless worker handoff in `execute_job.rs`).
///
/// Returns `Some(successor_attempt_id)` when a storage-issued successor attempt
/// was created and dispatched for the next resident engine to claim; returns
/// `None` (without failing noisily on known ineligible shapes) when the source
/// Attempt requires human/project re-admission, uses an external CLI runtime,
/// carries an attended `_coordinatorReportScope`, or is paused by the restart
/// storm guard.
pub(super) fn try_dispatch_restart_successor(
    ctx: &ServeContext,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
    fallback_projection_revision: Option<u64>,
    config_map: &Map<String, Value>,
) -> Option<String> {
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
        return None;
    }

    if let Some(ref guard) = ctx.auto_resume_pause_guard {
        eprintln!(
            "tofu-engine serve: auto-resume standing down for {attempt_id} ({guard}); waiting for manual Continue"
        );
        return None;
    }

    // The settled owner may have selected a required human answer. A resident
    // takeover cannot synthesize the owner action or reissue its model call.
    let retired_turn =
        read_turn_record(&ctx.client, ctx.owner_user_id, conversation_id, turn_id).ok()?;
    let options = retired_turn["settlement"]["resumeOptions"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let offers_continue = options
        .iter()
        .any(|option| option["operation"] == "continue");
    let offers_regenerate = options
        .iter()
        .any(|option| option["operation"] == "regenerate");
    if !offers_continue && !offers_regenerate {
        return None;
    }
    let has_completed_checkpoint = locate_source_checkpoint_archive(
        &ctx.client,
        ctx.owner_user_id,
        conversation_id,
        turn_id,
        attempt_id,
        config_map,
    )
    .is_some();
    let projection = retired_turn.get("projection").and_then(Value::as_object);
    let source_unproduced = projection.is_some_and(|p| {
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
    }) && retired_turn["settlement"]["usage"]["rounds"]
        .as_u64()
        .unwrap_or(0)
        == 0
        && retired_turn["settlement"]["usage"]["totalTokens"]
            .as_u64()
            .unwrap_or(0)
            == 0;
    let resume_operation = if !has_completed_checkpoint && source_unproduced && offers_regenerate {
        // The interrupted attempt died before Round 1 completed (no paid rounds
        // and no checkpoint archive). Regenerating replays cleanly from the
        // original input instead of failing with `checkpoint_not_found`.
        "regenerate"
    } else if offers_continue {
        "continue"
    } else {
        return None;
    };
    let expected_revision = retired_turn["projectionRevision"]
        .as_u64()
        .or(fallback_projection_revision)?;
    let successor_cmd = format!("restart-resume:{attempt_id}");
    let successor_cfg = sanitize_successor_config(config_map);
    let created = match create_successor_attempt(
        &ctx.client,
        ctx.owner_user_id,
        conversation_id,
        turn_id,
        resume_operation,
        expected_revision,
        successor_cfg,
        &successor_cmd,
    ) {
        Ok(val) => val,
        Err(err) => {
            eprintln!(
                "tofu-engine serve: create_successor_attempt for {attempt_id} failed: {}: {}",
                err.code, err.message
            );
            return None;
        }
    };
    let Some(successor_attempt_id) = created
        .get("attempt")
        .and_then(|a| a.get("attemptId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        eprintln!("tofu-engine serve: create_successor_attempt returned no attemptId: {created}");
        return None;
    };
    if let Err(err) = dispatch_attempt_worker(
        &ctx.client,
        ctx.owner_user_id,
        &successor_attempt_id,
        now_unix_ms(),
        &format!("{successor_cmd}:dispatch"),
    ) {
        eprintln!(
            "tofu-engine serve: dispatch_attempt_worker({successor_attempt_id}) failed: {}: {}",
            err.code, err.message
        );
        return None;
    }
    Some(successor_attempt_id)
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
                research_harvest_available: false,
                native_swarm: false,
                automation_execution: false,
                coordinator_report_available: false,
                trading_replay: None,
                coordinator_board_available: false,
                coordinator_deadline_available: false,
                coordinator_report_files_available: false,
                device_wait_available: false,
                device_wait_selector_available: false,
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
        let split_creds: Vec<&str> = provider_split.routes["model-fallback-split"]
            .iter()
            .map(|t| t.credential_id.as_str())
            .collect();
        assert_eq!(split_creds, vec!["cred-healthy"]);
        assert_eq!(route_ctx_split.window, Some(64_000));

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
            research_harvest_available: false,
            native_swarm: false,
            automation_execution: false,
            coordinator_report_available: false,
            trading_replay: None,
            coordinator_board_available: false,
            coordinator_deadline_available: false,
            coordinator_report_files_available: false,
            device_wait_available: false,
            device_wait_selector_available: false,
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
        assert!(provider_other.routes.contains_key("model-fb-other"));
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
