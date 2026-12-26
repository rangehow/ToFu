//! Lazy archival compaction summarizer constructed only when an L2/L3 ledger
//! compaction ticket fires, sharing the factory's circuit breaker and per-owner
//! OAuth token manager cache.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Value};
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::provider_routing::{RouteLookup, StorageProviderResolver};
use tofu_core_rs::engine::provider_wire::{
    ProviderNetworks, ResilientStreamingProvider, RetryBackoffConfig, WireEndpointTarget,
};
use tofu_storage_client::StorageV2Client;

use crate::execution_host::compaction_worker::{
    CompactionSummarizer, ProviderCompactionSummarizer,
};
use crate::execution_host::ops::{StartRequest, TaskIdentity};

use super::{
    compaction_usage_command_id, next_command_nonce, now_unix_ms, NativeEngineConfig,
    NativeEnginePortsFactory,
};

/// Lightweight routing metadata captured at turn start so background archival
/// compaction can lazily construct its `ProviderCompactionSummarizer` ONLY when
/// an actual L2/L3 compaction ticket fires — never paying OAuth/routing RPCs or
/// cloning `StartRequest.messages` / `provider.tools` on normal turns.
#[derive(Clone)]
pub(super) struct LazyCompactionSpec {
    config: NativeEngineConfig,
    provider_networks: Arc<ProviderNetworks>,
    circuit_breaker: Arc<tofu_core_rs::engine::provider_wire::ProviderCircuitBreaker>,
    oauth_managers: Arc<Mutex<HashMap<u64, Arc<tofu_core_rs::engine::oauth::OAuthTokenManager>>>>,
    model_routing_config_dir: PathBuf,
    client: Arc<StorageV2Client>,
    cancel: CancelToken,
    identity: TaskIdentity,
    model: String,
    fallback_model: Option<String>,
    explicit_model: Option<String>,
    working_dir: String,
    pub(super) fallback_context: Value,
}

impl LazyCompactionSpec {
    pub(super) fn capture(
        factory: &NativeEnginePortsFactory,
        task: &StartRequest,
        client: &Arc<StorageV2Client>,
    ) -> Self {
        let explicit_model = task
            .context
            .get("compactionModel")
            .or_else(|| task.context.get("compaction_model"))
            .or_else(|| task.context.get("summaryModel"))
            .or_else(|| task.context.get("summary_model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let working_dir = factory.workspace(task).to_string_lossy().into_owned();
        let mut fallback_ctx = serde_json::Map::new();
        if !working_dir.is_empty() {
            fallback_ctx.insert("workingDir".to_owned(), Value::String(working_dir.clone()));
        }
        for key in [
            "headlessRoute",
            "taskKind",
            "kind",
            "dagNodeId",
            "dagCoordinatorWake",
        ] {
            if let Some(val) = task.context.get(key) {
                fallback_ctx.insert(key.to_owned(), val.clone());
            }
        }
        if task.context.get("headlessCheckpoint").is_some() {
            // Only presence is checked by `provider_with_owner_route`.
            fallback_ctx.insert("headlessCheckpoint".to_owned(), Value::Bool(true));
        }
        let mut provider_meta = serde_json::Map::new();
        if let Some(provider_obj) = task.context.get("provider").and_then(Value::as_object) {
            for key in [
                "baseUrl",
                "base_url",
                "apiKey",
                "api_key",
                "protocol",
                "vendor",
                "providerId",
                "provider_id",
                "wireModel",
                "extraHeaders",
                "temperature",
            ] {
                if let Some(val) = provider_obj.get(key) {
                    provider_meta.insert(key.to_owned(), val.clone());
                }
            }
        }
        provider_meta.insert("maxTokens".to_owned(), json!(2048));
        fallback_ctx.insert("provider".to_owned(), Value::Object(provider_meta));

        Self {
            config: factory.config.clone(),
            provider_networks: Arc::clone(&factory.provider_networks),
            circuit_breaker: Arc::clone(&factory.circuit_breaker),
            oauth_managers: Arc::clone(&factory.oauth_managers),
            model_routing_config_dir: factory.model_routing_config_dir(),
            client: Arc::clone(client),
            cancel: factory.compaction_cancel(),
            identity: task.identity.clone(),
            model: task.model.clone(),
            fallback_model: task.fallback_model.clone(),
            explicit_model,
            working_dir,
            fallback_context: Value::Object(fallback_ctx),
        }
    }

    fn resolve(self) -> Option<Arc<ProviderCompactionSummarizer>> {
        let tenant = self
            .client
            .tenant_id()
            .map(|id| id.to_string())
            .unwrap_or_default();
        let config_dir = self.model_routing_config_dir.clone();
        let network = self
            .provider_networks
            .get(self.identity.owner_user_id, config_dir.clone())
            .ok()?;
        let oauth = {
            let mut cache = self
                .oauth_managers
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if let Some(existing) = cache.get(&self.identity.owner_user_id) {
                Arc::clone(existing)
            } else {
                let mgr = tofu_core_rs::engine::oauth::OAuthTokenManager::new(
                    Arc::new(Arc::clone(&self.client)),
                    Arc::new(tofu_core_rs::engine::oauth::RoutedOAuthRefreshTransport {
                        web_config: Default::default(),
                        owner_id: self.identity.owner_user_id,
                        route_service: network.routes,
                    }),
                    tofu_core_rs::engine::provider_routing::SecretKeySource::ConfigDir(
                        config_dir.clone(),
                    ),
                );
                cache.insert(self.identity.owner_user_id, Arc::clone(&mgr));
                mgr
            }
        };
        let resolver = StorageProviderResolver::for_storage_client(
            Arc::clone(&self.client),
            config_dir.clone(),
        )
        .with_aa_cache_root(config_dir)
        .with_oauth_manager(Arc::clone(&oauth));
        let circuit_breaker = Arc::clone(&self.circuit_breaker);
        let explicit_candidate = self.explicit_model.as_deref().and_then(|model| {
            let lookup = RouteLookup {
                tenant_id: tenant.clone(),
                ..RouteLookup::for_model(self.identity.owner_user_id, model)
            };
            resolver
                .resolve_all(&lookup)
                .ok()
                .filter(|routes| !routes.is_empty())
                .map(|routes| (model.to_owned(), routes))
        });
        let cheap_candidates = if explicit_candidate.is_some() {
            Vec::new()
        } else {
            resolver
                .resolve_cheap_compaction_candidates_vs_main_with_health(
                    self.identity.owner_user_id,
                    &tenant,
                    Some(&self.model),
                    Some(circuit_breaker.as_ref()),
                )
                .ok()
                .unwrap_or_default()
        };
        let mut routes_map: HashMap<String, Vec<WireEndpointTarget>> = HashMap::new();
        let mut ordered_models: Vec<String> = Vec::new();
        for (model_id, routes) in explicit_candidate.into_iter().chain(cheap_candidates) {
            let targets: Vec<WireEndpointTarget> = routes
                .into_iter()
                .map(|route| {
                    let cap = tofu_core_rs::engine::ledger_runtime::compaction_target_max_tokens(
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
        }
        let q = json!({
            "owner_user_id": self.identity.owner_user_id,
            "tenant_id": tenant,
        });
        let authority_doc = self
            .client
            .query("model_routing.get", q.as_object(), None, None)
            .ok()
            .and_then(|row| row.get("document").cloned());
        let main_market_price: Option<f64> =
            tofu_core_rs::engine::cost::lookup_model_pricing(&self.model, None)
                .map(|p| 0.85 * p.input_per_million + 0.15 * p.output_per_million)
                .filter(|&p| p > 0.0)
                .or_else(|| {
                    let doc = authority_doc.as_ref()?;
                    let models = doc.get("models").and_then(Value::as_array)?;
                    let m = models.iter().find(|m| {
                        m.get("model_id")
                            .and_then(Value::as_str)
                            .is_some_and(|mid| {
                                mid == self.model || self.model.ends_with(&format!("/{mid}"))
                            })
                    })?;
                    tofu_model_routing::capability_rank::extract_weighted_usd_price(
                        None,
                        m.as_object(),
                    )
                    .filter(|&p| p > 0.0)
                });
        let main_is_cheap_tagged = authority_doc
            .as_ref()
            .and_then(|doc| doc.get("models").and_then(Value::as_array))
            .is_some_and(|models| {
                models.iter().any(|m| {
                    m.get("model_id")
                        .and_then(Value::as_str)
                        .is_some_and(|mid| {
                            mid == self.model || self.model.ends_with(&format!("/{mid}"))
                        })
                        && m.get("capabilities")
                            .and_then(Value::as_array)
                            .is_some_and(|caps| caps.iter().any(|c| c.as_str() == Some("cheap")))
                })
            });
        let main_is_expensive_flagship = main_market_price.is_some() && !main_is_cheap_tagged;

        let (summary_model, fallback_models, summary_provider): (
            String,
            Vec<String>,
            Arc<dyn tofu_core_rs::engine::ports::ProviderPort>,
        ) = if let Some(first_model) = ordered_models.first().cloned() {
            if let Some(doc) = authority_doc.as_ref() {
                let mut extra =
                    tofu_core_rs::engine::supply_broker::resolve_healthy_fallback_models(
                        &resolver,
                        doc,
                        self.identity.owner_user_id,
                        &tenant,
                        &first_model,
                        "",
                        None,
                        true,
                        vec!["text".to_owned()],
                        2048,
                        &circuit_breaker,
                    );
                // Enforce strict savings ceiling on extra compaction fallbacks
                // so a cheap/flash worker never upgrades compaction onto a
                // flagship subscription route (e.g. `oauth_codex` `gpt-6.3-astra`).
                if let Some(main_p) = main_market_price {
                    extra.retain(|fb| {
                        if fb.model_id == self.model {
                            return false;
                        }
                        let fb_price =
                            tofu_core_rs::engine::cost::lookup_model_pricing(&fb.model_id, None)
                                .map(|p| 0.85 * p.input_per_million + 0.15 * p.output_per_million)
                                .filter(|&p| p > 0.0)
                                .or_else(|| {
                                    let models = doc.get("models").and_then(Value::as_array)?;
                                    let m = models.iter().find(|m| {
                                        m.get("model_id").and_then(Value::as_str)
                                            == Some(fb.model_id.as_str())
                                    })?;
                                    tofu_model_routing::capability_rank::extract_weighted_usd_price(
                                        None,
                                        m.as_object(),
                                    )
                                });
                        fb_price.is_some_and(|p| p < main_p)
                    });
                } else {
                    extra.retain(|fb| fb.model_id != self.model);
                }
                for fb in &mut extra {
                    for target in &mut fb.targets {
                        target.max_tokens =
                            tofu_core_rs::engine::ledger_runtime::compaction_target_max_tokens(
                                Some(target.max_tokens),
                                target.inference_profile.as_ref(),
                            );
                    }
                }
                let added = tofu_core_rs::engine::supply_broker::extend_routes_with_fallbacks(
                    &mut routes_map,
                    extra,
                );
                ordered_models.extend(added);
            }
            let fallbacks: Vec<String> = ordered_models.into_iter().skip(1).collect();
            let transport = network.transport;
            (
                first_model,
                fallbacks,
                Arc::new(ResilientStreamingProvider {
                    routes: routes_map,
                    transport,
                    retry: RetryBackoffConfig {
                        max_retries_per_endpoint: 0,
                        max_total_attempts: 4,
                        ..RetryBackoffConfig::default()
                    },
                    temperature: None,
                    tools: None,
                    reasoning: Some(
                        tofu_core_rs::engine::ledger_runtime::compaction_minimal_reasoning(),
                    ),
                    lineage: format!("{}:compaction", self.identity.conversation_id),
                    working_dir: self.working_dir,
                    trace_id: format!("native-{}-ledger-compaction", self.identity.attempt_id),
                    sleep_fn: None,
                    circuit_breaker: Some(circuit_breaker),
                    wire_extras: None,
                    oauth_manager: Some(oauth),
                    owner_user_id: self.identity.owner_user_id,
                    lazy_fallback_routes: None,
                }),
            )
        } else if main_is_expensive_flagship && self.explicit_model.is_none() {
            // Never self-compact a flagship model (e.g. `gpt-6.3-astra`) at 0%
            // cache hit when no healthy strictly-cheaper summarizer exists;
            // returning `None` lets the unified ledger seal episodes via its
            // zero-cost deterministic path (`fallback_deterministic: true`).
            return None;
        } else {
            // Fall back to the task's own already-admitted route, stripping
            // tools and reasoning/thinking effort so JSON sealing never
            // pays reasoning-token overhead, without ever cloning messages.
            let mut fallback_identity = self.identity.clone();
            fallback_identity.conversation_id =
                format!("{}:compaction", self.identity.conversation_id);
            let mut fallback_ctx = self.fallback_context;
            if let Some(provider_obj) = fallback_ctx
                .get_mut("provider")
                .and_then(Value::as_object_mut)
            {
                provider_obj.insert(
                    "reasoning".to_owned(),
                    tofu_core_rs::engine::ledger_runtime::compaction_minimal_reasoning(),
                );
            }
            let summary_task = StartRequest {
                identity: fallback_identity,
                model: self.model.clone(),
                fallback_model: self.fallback_model,
                auto_turn_retry_max: 0,
                messages: Vec::new(),
                content: String::new(),
                base_revision: 0,
                context: fallback_ctx,
            };
            let mut fallback_factory = NativeEnginePortsFactory::new(self.config)
                .with_model_routing_config_dir(self.model_routing_config_dir);
            fallback_factory.provider_networks = self.provider_networks;
            fallback_factory.circuit_breaker = self.circuit_breaker;
            fallback_factory.oauth_managers = self.oauth_managers;
            let provider = fallback_factory
                .provider_with_tools(&summary_task, false)
                .ok()?;
            (self.model, Vec::new(), provider)
        };
        let owner = self.identity.owner_user_id;
        let conv = self.identity.conversation_id;
        let task_id = self.identity.task_id;
        let usage_client = self.client;
        let cancel = self.cancel;
        Some(Arc::new(
            ProviderCompactionSummarizer::new(summary_provider, summary_model)
                .with_fallback_models(fallback_models)
                .with_cancel(cancel)
                .with_usage_hook(Arc::new(move |used_model, usage| {
                    let prompt = usage
                        .get("prompt_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let completion = usage
                        .get("completion_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let ts_ms = now_unix_ms();
                    let record_key = format!("u{owner}:{conv}:{ts_ms}");
                    let put_payload = json!({
                        "namespace": "compaction_usage_v1",
                        "key": record_key,
                        "value": {
                            "ownerUserId": owner,
                            "conversationId": conv,
                            "taskId": task_id,
                            "model": used_model,
                            "promptTokens": prompt,
                            "completionTokens": completion,
                            "recordedAtMs": ts_ms,
                        },
                    });
                    let nonce = next_command_nonce();
                    let (put_payload, cmd_id) =
                        compaction_usage_command_id(owner, &task_id, ts_ms, nonce, put_payload);
                    let _ = usage_client.command(
                        "record.put",
                        put_payload.as_object(),
                        Some(&cmd_id),
                        None,
                    );
                })),
        ))
    }
}

/// Defers compaction provider/OAuth/route resolution until an archival
/// compaction ticket actually fires. Caches the first successful summarizer
/// in `resolved` without latching transient resolution failures (`None`)
/// permanently.
pub(super) struct LazyCompactionSummarizer {
    spec: LazyCompactionSpec,
    pub(super) resolved: OnceLock<Arc<ProviderCompactionSummarizer>>,
}

impl LazyCompactionSummarizer {
    pub(super) fn new(spec: LazyCompactionSpec) -> Self {
        Self {
            spec,
            resolved: OnceLock::new(),
        }
    }

    fn resolve(&self) -> Option<Arc<ProviderCompactionSummarizer>> {
        if let Some(cached) = self.resolved.get() {
            return Some(Arc::clone(cached));
        }
        if self.spec.cancel.is_cancelled() {
            return None;
        }
        let resolved = self.spec.clone().resolve()?;
        let _ = self.resolved.set(Arc::clone(&resolved));
        Some(resolved)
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
