//! Supervise owner-scoped Knowledge visual descriptions and settle exact claims.

use serde_json::{json, Value};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tofu_contracts::knowledge_enrichment::{CLAIM_LEASE_SECONDS, DESCRIPTION_OUTPUT_TOKENS};
use tofu_core_rs::engine::{
    cancel::CancelToken,
    context::estimate_messages_tokens,
    provider_routing::{
        ModelRoutingStore, ResolvedProviderRoute, RouteLookup, StorageProviderResolver,
    },
    provider_wire::{ProviderCircuitBreaker, StreamingTransportPort},
    serve::load_claimed_knowledge_image,
    types::{Message, ProviderOutcome, Role},
};
use tofu_knowledge_studio::knowledge::enrichment::{
    op_build_asset_update, op_parse_stream_result, op_vision_prompt,
};
use tofu_model_routing::{
    capability_rank::load_cached_aa_snapshot,
    native_route::capability_routes_for_authority_with_intelligence, selection::CompiledAuthority,
};
use tofu_storage_client::{StorageError, StorageV2Client};
use tokio::sync::Notify;

use crate::{logging::Logger, metered_text, timer_schedule::Stop};

pub(crate) struct KnowledgeEnrichment {
    storage: Arc<StorageV2Client>,
    data_dir: PathBuf,
    circuit_breaker: Arc<ProviderCircuitBreaker>,
    pub(crate) wake: Arc<Notify>,
}

struct VisionRoute {
    resolved: ResolvedProviderRoute,
    context: u64,
    output: u64,
}

struct CancelDrainOnDrop {
    cancel: CancelToken,
    abort: tokio::task::AbortHandle,
    disarmed: bool,
}

impl Drop for CancelDrainOnDrop {
    fn drop(&mut self) {
        if !self.disarmed {
            self.cancel.cancel("server shutdown");
            self.abort.abort();
        }
    }
}

impl KnowledgeEnrichment {
    pub(crate) fn new(storage: Arc<StorageV2Client>, data_dir: PathBuf) -> Self {
        Self {
            storage,
            data_dir,
            circuit_breaker: ProviderCircuitBreaker::new(3, Duration::from_secs(30)),
            wake: Arc::new(Notify::new()),
        }
    }

    pub(crate) fn with_circuit_breaker(
        mut self,
        circuit_breaker: Arc<ProviderCircuitBreaker>,
    ) -> Self {
        self.circuit_breaker = circuit_breaker;
        self
    }

    pub(crate) async fn run(
        self: Arc<Self>,
        stop: Arc<Stop>,
        logger: Arc<Logger>,
        transport: impl Fn() -> Option<Arc<dyn StreamingTransportPort>>,
    ) {
        while !stop.is_cancelled() {
            let retry_lease = if let Some(transport) = transport() {
                let cancel = CancelToken::new();
                let work = Arc::clone(&self);
                let worker_cancel = cancel.clone();
                let mut job =
                    tokio::task::spawn_blocking(move || work.drain(transport, &worker_cancel));
                let mut cancel_guard = CancelDrainOnDrop {
                    cancel: cancel.clone(),
                    abort: job.abort_handle(),
                    disarmed: false,
                };
                tokio::select! {
                    result = &mut job => {
                        cancel_guard.disarmed = true;
                        match result {
                            Ok(Ok(retry)) => retry,
                            Ok(Err(error)) => {
                                logger.warn("server.knowledge_enrichment", &[("code", error.code)]);
                                true
                            }
                            Err(_) => {
                                logger.warn("server.knowledge_enrichment", &[("code", "worker_unavailable".into())]);
                                true
                            }
                        }
                    }
                    _ = stop.cancelled() => {
                        // Relay `Stop::cancel`'s single-permit notification so
                        // sibling multi-owner enrichment tasks also wake.
                        stop.cancel();
                        cancel.cancel("server shutdown");
                        let _ = job.await;
                        cancel_guard.disarmed = true;
                        return;
                    }
                }
            } else {
                false
            };

            if retry_lease {
                tokio::select! {
                    _ = stop.cancelled() => {
                        stop.cancel();
                        return;
                    }
                    _ = self.wake.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(CLAIM_LEASE_SECONDS)) => {}
                }
            } else {
                tokio::select! {
                    _ = stop.cancelled() => {
                        stop.cancel();
                        return;
                    }
                    _ = self.wake.notified() => {}
                }
            }
        }
    }

    fn drain(
        &self,
        transport: Arc<dyn StreamingTransportPort>,
        cancel: &CancelToken,
    ) -> Result<bool, StorageError> {
        if cancel.is_cancelled() {
            return Ok(false);
        }
        let owner = self.storage.owner_id();
        let scope = json!({"user_id":owner});
        let activity = || {
            self.storage.query(
                "knowledge.enrichment.activity",
                scope.as_object(),
                None,
                None,
            )
        };
        let pending = |activity: &Value| {
            activity["visual_enrichment"] == true
                && activity["pending_assets"]
                    .as_u64()
                    .is_some_and(|count| count > 0)
        };
        if !pending(&activity()?) || cancel.is_cancelled() {
            return Ok(false);
        }
        let Some(route) = self.select_route() else {
            return Ok(false);
        };
        while !cancel.is_cancelled() {
            let intent = uuid::Uuid::new_v4().to_string();
            let row = self.storage.command(
                "knowledge.asset.claim",
                scope.as_object(),
                Some(&format!("knowledge.asset.claim:{owner}:{intent}")),
                None,
            )?;
            if row.is_null() {
                return activity().map(|state| pending(&state));
            }
            self.describe_and_settle(&row, &intent, &route, transport.clone(), cancel)?;
        }
        Ok(false)
    }

    fn select_route(&self) -> Option<VisionRoute> {
        let owner = self.storage.owner_id();
        let mut authority = self.storage.get_authority(owner, "").ok().flatten()?;
        let revision = authority["revision"].as_u64()?;
        let authority = CompiledAuthority::from_normalized(authority["document"].take()).ok()?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_secs_f64();
        let aa_snapshot = load_cached_aa_snapshot(&self.data_dir, now);
        let offered = capability_routes_for_authority_with_intelligence(
            &authority,
            "vision",
            &["openai".into(), "local".into(), "local_serve".into()],
            now,
            aa_snapshot.as_deref(),
        )
        .ok()?;
        let resolver = StorageProviderResolver::for_storage_client(
            self.storage.clone(),
            self.data_dir.join("config"),
        );
        offered.iter().find_map(|choice| {
            let lookup = RouteLookup {
                owner_user_id: owner,
                tenant_id: String::new(),
                model_id: choice["model_id"].as_str()?.to_owned(),
                creator_id: choice["creator_id"]
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned),
                preferred_provider_id: Some(choice["provider_id"].as_str()?.to_owned()),
                offering_id: Some(choice["offering_id"].as_str()?.to_owned()),
                deployment_id: None,
            };
            let route = resolver.resolve(&lookup).ok()?;
            let output = route.max_output_tokens?.min(DESCRIPTION_OUTPUT_TOKENS);
            let context = route.local_zero_price_context(output)?;
            (route.revision == revision).then_some(VisionRoute {
                resolved: route,
                context,
                output,
            })
        })
    }

    fn describe_and_settle(
        &self,
        row: &Value,
        intent: &str,
        route: &VisionRoute,
        transport: Arc<dyn StreamingTransportPort>,
        cancel: &CancelToken,
    ) -> Result<(), StorageError> {
        let owner = self.storage.owner_id();
        let asset_id = row["id"].as_str().ok_or_else(invalid_receipt)?;
        let claim_time = row["updated_at"]
            .as_f64()
            .filter(|value| value.is_finite() && *value > 0.0)
            .ok_or_else(invalid_receipt)?;
        let mut update =
            json!({"mode":"missing","user_id":owner,"asset_id":asset_id,"worker_intent_id":intent});
        if let Some(image) = load_claimed_knowledge_image(&self.data_dir, owner, row) {
            let prompt =
                op_vision_prompt(&json!({"page":row["page"]})).map_err(|_| invalid_receipt())?;
            let mut message =
                Message::text(Role::User, prompt.as_str().ok_or_else(invalid_receipt)?);
            message.images.push(image);
            let messages = vec![message];
            let model_result = if estimate_messages_tokens(&messages)
                .checked_add(route.output)
                .is_some_and(|tokens| tokens <= route.context)
            {
                Some(metered_text::invoke(metered_text::InvokeRequest {
                    owner_user_id: owner,
                    route: route.resolved.clone(),
                    output_tokens: route.output,
                    transport,
                    lineage: "knowledge_visual_enrichment",
                    trace_id: format!("knowledge-vision:{owner}:{intent}"),
                    messages,
                    cancel,
                    circuit_breaker: Some(Arc::clone(&self.circuit_breaker)),
                    oauth_manager: None,
                }))
            } else {
                None
            };
            if cancel.is_cancelled() {
                return Ok(());
            }
            update["mode"] = json!("failed");
            update["error"] =
                json!("The configured vision model did not return a complete description.");
            if let Some((
                ProviderOutcome::Completed {
                    text,
                    tool_calls,
                    finish_reason,
                    ..
                },
                true,
            )) = model_result
            {
                if tool_calls.is_empty() && finish_reason.as_str() == "stop" {
                    if let Ok(result) = op_parse_stream_result(&json!({"message":text})) {
                        update["mode"] = json!("ready");
                        update["row"] = row.clone();
                        update["description"] = result["description"].clone();
                        update["model"] = json!(&route.resolved.logical_model_id);
                    }
                }
            }
        }
        if cancel.is_cancelled() {
            return Ok(());
        }
        let mut command = op_build_asset_update(&update).map_err(|_| invalid_receipt())?;
        let command_id = command["command_id"].take();
        command
            .as_object_mut()
            .ok_or_else(invalid_receipt)?
            .remove("command_id");
        command["user_id"] = json!(owner);
        command["asset_id"] = json!(asset_id);
        command["expected_claim_updated_at"] = json!(claim_time);
        match self.storage.command(
            "knowledge.asset.update",
            command.as_object(),
            command_id.as_str(),
            None,
        ) {
            Ok(receipt) if receipt["updated"].is_boolean() => Ok(()),
            Err(error) if error.code == "database_conflict" => Ok(()),
            Ok(_) => Err(invalid_receipt()),
            Err(error) => Err(error),
        }
    }
}

fn invalid_receipt() -> StorageError {
    StorageError::new(
        "knowledge_enrichment_integrity",
        "Invalid Knowledge enrichment receipt",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::LogLevel;
    use crate::test_support::{
        seed_local_routing, sse_chat_body, sse_tool_call_body, ScriptTransport, TestAuthority,
    };
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use sha2::{Digest, Sha256};
    use tofu_core_rs::engine::provider_wire::TransportFailure;

    const OWNER: u64 = 7;
    const PNG_1X1_B64: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aQcwAAAAASUVORK5CYII=";

    fn seed_visual_asset(
        client: &StorageV2Client,
        data_dir: &std::path::Path,
        doc_id: &str,
        asset_id: &str,
        write_file: bool,
    ) {
        let image = STANDARD.decode(PNG_1X1_B64).expect("decode png");
        let sha = format!("{:x}", Sha256::digest(&image));
        let stored_name = format!("{asset_id}.png");
        if write_file {
            let assets_dir = data_dir.join(format!("knowledge-files/{OWNER}/assets"));
            std::fs::create_dir_all(&assets_dir).unwrap();
            std::fs::write(assets_dir.join(&stored_name), &image).unwrap();
        }
        client
            .command(
                "knowledge.settings.patch",
                json!({"user_id": OWNER, "enabled": true, "visual_enrichment": true}).as_object(),
                Some(&format!("consent-{asset_id}")),
                None,
            )
            .expect("enable visual enrichment");
        client
            .command(
                "knowledge.document.create",
                json!({
                    "user_id": OWNER,
                    "document_id": doc_id,
                    "document": {
                        "id": doc_id,
                        "name": "Fixture Image Doc",
                        "kind": "image",
                        "stored_name": format!("{doc_id}.png"),
                        "sha256": sha,
                        "size_bytes": image.len(),
                        "method": "fixture",
                        "text_chars": 5,
                        "chunk_count": 1,
                        "scope": "library",
                        "created_at": 100,
                        "updated_at": 100,
                        "chunks": [{"ordinal": 0, "content": "image", "search_text": "image", "assets": [{"id": asset_id, "relation": "primary"}]}],
                        "assets": [{
                            "id": asset_id,
                            "ordinal": 0,
                            "kind": "image",
                            "mime_type": "image/png",
                            "stored_name": stored_name,
                            "size_bytes": image.len(),
                            "sha256": sha,
                            "page": 1,
                            "enrichment_status": "pending",
                            "created_at": 100,
                            "updated_at": 100,
                        }],
                    }
                })
                .as_object(),
                Some(&format!("create-doc-{doc_id}")),
                None,
            )
            .expect("create knowledge document");
    }

    fn setup_vision_route(client: &StorageV2Client, data_dir: &std::path::Path) {
        let cfg = data_dir.join("config");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(cfg.join("server_config.json"), "{}").unwrap();
        seed_local_routing(
            client,
            OWNER,
            "",
            "fixture-vision",
            &["vision"],
            json!({"currency":"USD","unit":"per_million_tokens","input":0,"output":0,"cache_read":0,"cache_write":0}),
            16_384,
            256,
        );
    }

    #[test]
    fn drain_short_circuits_when_no_pending_assets_or_no_vision_route() {
        let authority = TestAuthority::start(OWNER);
        let client = authority.client();
        let data_dir = tempfile::tempdir().expect("data dir");
        let worker = KnowledgeEnrichment::new(Arc::clone(&client), data_dir.path().to_path_buf());
        let transport = ScriptTransport::new(vec![]);

        // Fresh authority: no pending assets -> Ok(false), never calls claim.
        assert!(!worker
            .drain(
                Arc::clone(&transport) as Arc<dyn StreamingTransportPort>,
                &CancelToken::new(),
            )
            .expect("empty drain"));
        assert!(!authority
            .seen_operations()
            .iter()
            .any(|op| op == "knowledge.asset.claim"));

        // Seed a pending asset, but no vision model route -> still Ok(false), never claims.
        seed_visual_asset(
            &client,
            data_dir.path(),
            "doc-no-route",
            "asset-no-route",
            true,
        );
        assert!(!worker
            .drain(
                Arc::clone(&transport) as Arc<dyn StreamingTransportPort>,
                &CancelToken::new(),
            )
            .expect("no vision route"));
        assert!(!authority
            .seen_operations()
            .iter()
            .any(|op| op == "knowledge.asset.claim"));
        assert_eq!(transport.calls(), 0);
    }

    #[test]
    fn drain_settles_missing_ready_and_failed_assets_cleanly() {
        // 1. Missing image file on disk -> settles as failed ("Stored image asset is missing") without calling provider.
        {
            let authority = TestAuthority::start(OWNER);
            let client = authority.client();
            let data_dir = tempfile::tempdir().expect("data dir");
            setup_vision_route(&client, data_dir.path());
            let worker =
                KnowledgeEnrichment::new(Arc::clone(&client), data_dir.path().to_path_buf());
            seed_visual_asset(
                &client,
                data_dir.path(),
                "doc-missing",
                "asset-missing",
                false,
            );
            let unused_transport = ScriptTransport::new(vec![]);
            assert!(!worker
                .drain(
                    Arc::clone(&unused_transport) as Arc<dyn StreamingTransportPort>,
                    &CancelToken::new(),
                )
                .expect("missing asset settled"));
            assert_eq!(unused_transport.calls(), 0);
            let missing_asset = client
                .query(
                    "knowledge.asset.get",
                    json!({"user_id": OWNER, "asset_id": "asset-missing"}).as_object(),
                    None,
                    None,
                )
                .expect("read missing asset");
            assert_eq!(missing_asset["enrichment_status"], "failed");
            assert_eq!(
                missing_asset["enrichment_error"],
                "Stored image asset is missing"
            );
        }

        // 2. Valid image + valid vision reply -> settles as ready with model description.
        {
            let authority = TestAuthority::start(OWNER);
            let client = authority.client();
            let data_dir = tempfile::tempdir().expect("data dir");
            setup_vision_route(&client, data_dir.path());
            let worker =
                KnowledgeEnrichment::new(Arc::clone(&client), data_dir.path().to_path_buf());
            seed_visual_asset(&client, data_dir.path(), "doc-ready", "asset-ready", true);
            let ready_transport = ScriptTransport::new(vec![Ok(sse_chat_body(
                &["A crisp blue test pixel on a light background."],
                "stop",
                json!({"prompt_tokens": 32, "completion_tokens": 12}),
            ))]);
            assert!(!worker
                .drain(
                    Arc::clone(&ready_transport) as Arc<dyn StreamingTransportPort>,
                    &CancelToken::new(),
                )
                .expect("ready asset settled"));
            let ready_asset = client
                .query(
                    "knowledge.asset.get",
                    json!({"user_id": OWNER, "asset_id": "asset-ready"}).as_object(),
                    None,
                    None,
                )
                .expect("read ready asset");
            assert_eq!(
                ready_transport.calls(),
                1,
                "ready_asset={ready_asset}, seen={:?}",
                authority.seen_operations()
            );
            assert_eq!(ready_asset["enrichment_status"], "ready");
            assert_eq!(
                ready_asset["description"],
                "A crisp blue test pixel on a light background."
            );
        }

        // 3. Vision provider returns tool_calls (invalid) -> settles as failed.
        {
            let authority = TestAuthority::start(OWNER);
            let client = authority.client();
            let data_dir = tempfile::tempdir().expect("data dir");
            setup_vision_route(&client, data_dir.path());
            let worker =
                KnowledgeEnrichment::new(Arc::clone(&client), data_dir.path().to_path_buf());
            seed_visual_asset(&client, data_dir.path(), "doc-fail", "asset-fail", true);
            let fail_transport = ScriptTransport::new(vec![Ok(sse_tool_call_body(
                "unexpected_tool",
                json!({"prompt_tokens": 32, "completion_tokens": 5}),
            ))]);
            assert!(!worker
                .drain(
                    Arc::clone(&fail_transport) as Arc<dyn StreamingTransportPort>,
                    &CancelToken::new(),
                )
                .expect("failed asset settled"));
            assert_eq!(fail_transport.calls(), 1);
            let fail_asset = client
                .query(
                    "knowledge.asset.get",
                    json!({"user_id": OWNER, "asset_id": "asset-fail"}).as_object(),
                    None,
                    None,
                )
                .expect("read failed asset");
            assert_eq!(fail_asset["enrichment_status"], "failed");
            assert_eq!(
                fail_asset["enrichment_error"],
                "The configured vision model did not return a complete description."
            );
        }
    }

    #[test]
    fn describe_and_settle_handles_invalid_receipt_cancellation_and_stale_conflict() {
        let authority = TestAuthority::start(OWNER);
        let client = authority.client();
        let data_dir = tempfile::tempdir().expect("data dir");
        setup_vision_route(&client, data_dir.path());
        let worker = KnowledgeEnrichment::new(Arc::clone(&client), data_dir.path().to_path_buf());
        let route = worker.select_route().expect("vision route selected");

        // Malformed claim row (missing id or non-positive updated_at) -> knowledge_enrichment_integrity.
        let err = worker
            .describe_and_settle(
                &json!({"updated_at": 100.0}),
                "intent-1",
                &route,
                ScriptTransport::new(vec![]) as Arc<dyn StreamingTransportPort>,
                &CancelToken::new(),
            )
            .expect_err("missing id refused");
        assert_eq!(err.code, "database_internal");
        assert_eq!(err.wire_code, "knowledge_enrichment_integrity");

        let err = worker
            .describe_and_settle(
                &json!({"id": "a1", "updated_at": 0.0}),
                "intent-2",
                &route,
                ScriptTransport::new(vec![]) as Arc<dyn StreamingTransportPort>,
                &CancelToken::new(),
            )
            .expect_err("zero updated_at refused");
        assert_eq!(err.code, "database_internal");
        assert_eq!(err.wire_code, "knowledge_enrichment_integrity");

        // Pre-cancelled token returns Ok(()) without issuing knowledge.asset.update.
        let cancelled = CancelToken::new();
        cancelled.cancel("shutdown");
        worker
            .describe_and_settle(
                &json!({"id": "a-cancel", "updated_at": 123.0}),
                "intent-cancel",
                &route,
                ScriptTransport::new(vec![]) as Arc<dyn StreamingTransportPort>,
                &cancelled,
            )
            .expect("cancelled settlement skips storage write");
        assert!(!authority
            .seen_operations()
            .iter()
            .any(|op| op == "knowledge.asset.update"));

        // database_conflict on knowledge.asset.update (stale claim) is treated as benign Ok(()).
        authority
            .set_fault(|op, _| (op == "knowledge.asset.update").then_some("database_conflict"));
        worker
            .describe_and_settle(
                &json!({"id": "a-conflict", "updated_at": 123.0}),
                "intent-conflict",
                &route,
                ScriptTransport::new(vec![Err(TransportFailure::Cancelled)])
                    as Arc<dyn StreamingTransportPort>,
                &CancelToken::new(),
            )
            .expect("stale claim database_conflict handled cleanly");
    }

    #[test]
    fn run_loop_exits_promptly_when_stop_is_signalled() {
        let authority = TestAuthority::start(OWNER);
        let client = authority.client();
        let data_dir = tempfile::tempdir().expect("data dir");
        let worker = Arc::new(KnowledgeEnrichment::new(
            Arc::clone(&client),
            data_dir.path().to_path_buf(),
        ));
        let stop = Arc::new(Stop::default());
        let logger = Logger::new(LogLevel::Error, None).expect("test logger");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(async {
            let stop_trigger = Arc::clone(&stop);
            let task = tokio::spawn(Arc::clone(&worker).run(Arc::clone(&stop), logger, || None));
            tokio::task::yield_now().await;
            stop_trigger.cancel();
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .expect("run loop exited before timeout")
                .expect("run loop task joined cleanly");
        });
    }
}
