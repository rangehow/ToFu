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
    provider_wire::StreamingTransportPort,
    serve::load_claimed_knowledge_image,
    types::{Message, ProviderOutcome, Role},
};
use tofu_knowledge_studio::knowledge::enrichment::{
    op_build_asset_update, op_parse_stream_result, op_vision_prompt,
};
use tofu_model_routing::{
    native_route::capability_routes_for_authority, selection::CompiledAuthority,
};
use tofu_storage_client::{StorageError, StorageV2Client};
use tokio::sync::Notify;

use crate::{logging::Logger, metered_text, timer_schedule::Stop};

pub(crate) struct KnowledgeEnrichment {
    storage: Arc<StorageV2Client>,
    data_dir: PathBuf,
    pub(crate) wake: Arc<Notify>,
}

struct VisionRoute {
    resolved: ResolvedProviderRoute,
    context: u64,
    output: u64,
}

impl KnowledgeEnrichment {
    pub(crate) fn new(storage: Arc<StorageV2Client>, data_dir: PathBuf) -> Self {
        Self {
            storage,
            data_dir,
            wake: Arc::new(Notify::new()),
        }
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
                tokio::select! {
                    result = &mut job => match result {
                        Ok(Ok(retry)) => retry,
                        Ok(Err(error)) => {
                            logger.warn("server.knowledge_enrichment", &[("code", error.code)]);
                            true
                        }
                        Err(_) => {
                            logger.warn("server.knowledge_enrichment", &[("code", "worker_unavailable".into())]);
                            true
                        }
                    },
                    _ = stop.cancelled() => {
                        cancel.cancel("server shutdown");
                        let _ = job.await;
                        return;
                    }
                }
            } else {
                false
            };

            if retry_lease {
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = self.wake.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(CLAIM_LEASE_SECONDS)) => {}
                }
            } else {
                tokio::select! {
                    _ = stop.cancelled() => return,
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
        if !pending(&activity()?) {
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
        let offered = capability_routes_for_authority(
            &authority,
            "vision",
            &["openai".into(), "local".into(), "local_serve".into()],
            now,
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
                Some(metered_text::invoke(
                    route.resolved.clone(),
                    route.output,
                    transport,
                    "knowledge_visual_enrichment",
                    format!("knowledge-vision:{owner}:{intent}"),
                    messages,
                    cancel,
                ))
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
