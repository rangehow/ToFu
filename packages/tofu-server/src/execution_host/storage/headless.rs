//! Headless text and client tools share the resident Session and task-result store.
//! There is no saved-conversation or built-in-tool authority in these ports.

use super::*;
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::ports::{ProviderPort, ProviderRequest, StreamItem};
use tofu_core_rs::engine::storage_v2::{
    owns_sqlite_headless_tool_record, owns_tofudb_headless_tool_record, paid_headless_round_id,
    PaidHeadlessProtocol, PAID_CONTEXT,
};
use tofu_core_rs::engine::types::ProviderOutcome;

struct PaidHeadlessProvider {
    provider: Arc<dyn ProviderPort>,
    admit: Arc<PaidHeadlessAdmitter>,
    route: PaidHeadlessRoute,
    task_id: String,
}

impl ProviderPort for PaidHeadlessProvider {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        let Some(request_id) =
            paid_headless_round_id(self.route.owner, &self.task_id, request.round)
        else {
            return ProviderOutcome::Internal {
                detail: "headless_billing_identity_invalid".into(),
            };
        };
        if request.model != self.route.price.model {
            return ProviderOutcome::Internal {
                detail: "headless_billing_route_changed".into(),
            };
        }
        let mut settlement = None;
        let mut authorize = || {
            settlement = Some((self.admit)(&self.route, &request_id)?);
            Ok(())
        };
        let output_tokens = self.route.price.output_tokens;
        let (outcome, evidence) = match self.route.protocol {
            PaidHeadlessProtocol::OpenAi => self.provider.stream_authorized_metered_chat(
                request,
                on_item,
                cancel,
                output_tokens,
                &mut authorize,
            ),
            PaidHeadlessProtocol::Anthropic => self.provider.stream_authorized_metered_messages(
                request,
                on_item,
                cancel,
                output_tokens,
                &mut authorize,
            ),
        };
        if !evidence.entered_transport {
            return outcome;
        }
        // Unknown wire evidence retains this round's original hold and must
        // prevent the Session from publishing a tool request or resending.
        let Some((settle, usage)) = settlement.zip(evidence.usage) else {
            return ProviderOutcome::Internal {
                detail: "billing_pending_usage".into(),
            };
        };
        match settle(usage) {
            Ok(()) => outcome,
            Err(detail) => ProviderOutcome::Internal { detail },
        }
    }
}

impl NativeEnginePortsFactory {
    pub(super) fn headless_ports(&self, task: &StartRequest) -> Result<EnginePorts, HostError> {
        use tofu_core_rs::engine::storage_v2::HeadlessTaskStore;
        use tofu_core_rs::engine::tools::ClientOnlyToolPort;

        let Some(client) = &self.config.storage_client else {
            return Err(HostError::LaunchFailed {
                detail: "Headless tasks require configured storage.".into(),
            });
        };
        let checkpoint = &task.context["headlessCheckpoint"];
        let version = checkpoint["version"].as_u64().unwrap_or(0);
        let store = HeadlessTaskStore::new(
            Arc::clone(client),
            task.identity.owner_user_id,
            &task.identity.task_id,
            checkpoint["record"].clone(),
            version,
        )
        .map_err(|error| HostError::LaunchFailed {
            detail: error.message,
        })?;

        let mut routed = task.clone();
        let specs = routed.context["provider"]["tools"]
            .as_array_mut()
            .ok_or_else(|| HostError::InvalidRequest {
                field: "tools",
                detail: "Expected a client tool array.".into(),
            })?;
        let registry = Arc::clone(&self.command_registry);
        let owner = task.identity.owner_user_id;
        let id = &task.identity.task_id;
        let tools = if specs.is_empty() {
            ClientOnlyToolPort::text_only(registry, owner, id)
        } else {
            ClientOnlyToolPort::new(registry, owner, id, specs).map_err(|detail| {
                HostError::InvalidRequest {
                    field: "tools",
                    detail,
                }
            })?
        };
        let provider: Arc<dyn ProviderPort> = if let Some(value) = task.context.get(PAID_CONTEXT) {
            let unavailable = || HostError::LaunchFailed {
                detail: "Invalid paid Headless route binding".into(),
            };
            let price: PaidHeadlessRoute =
                serde_json::from_value(value.clone()).map_err(|_| unavailable())?;
            let admit = self
                .paid_headless_admitter
                .as_ref()
                .ok_or_else(unavailable)?;
            let owns_registered_task = match client.backend() {
                tofu_storage_client::StorageBackend::Sqlite => {
                    price.storage_tenant.is_none()
                        && owns_sqlite_headless_tool_record(&checkpoint["record"], id, owner)
                }
                tofu_storage_client::StorageBackend::TofuDb => {
                    client.tenant_id().is_some_and(|tenant| {
                        price.storage_tenant == Some(tenant)
                            && owns_tofudb_headless_tool_record(
                                &checkpoint["record"],
                                id,
                                owner,
                                tenant,
                            )
                    })
                }
                _ => false,
            };
            if price.owner != owner
                || price.wallet.is_empty()
                || !price.price.tenant_label.is_empty()
                || price.price.model != task.model
                || !price.price.valid()
                || task.fallback_model.is_some()
                || paid_headless_round_id(owner, id, 1).is_none()
                || !owns_registered_task
                || task.context["headlessRoute"].is_object()
            {
                return Err(unavailable());
            }
            let provider = self.provider(&routed)?;
            Arc::new(PaidHeadlessProvider {
                provider,
                admit: Arc::clone(admit),
                route: price,
                task_id: id.clone(),
            })
        } else {
            self.provider(&routed)?
        };
        let context_schemas =
            crate::execution_host::engine::extract_context_tool_schemas(&task.context);
        let tool_schemas = (!context_schemas.is_empty()).then_some(context_schemas);
        Ok(self.headless_engine_ports(provider, Arc::new(tools), Arc::new(store), tool_schemas))
    }

    pub(super) fn owner_wire_targets(
        &self,
        task: &StartRequest,
        selection: &serde_json::Map<String, Value>,
        provider: &serde_json::Map<String, Value>,
    ) -> Result<Vec<WireEndpointTarget>, HostError> {
        use tofu_core_rs::engine::oauth::{OAuthTokenManager, RustlsOAuthRefreshTransport};
        use tofu_core_rs::engine::provider_routing::{RouteLookup, SecretKeySource};

        let field = |key: &str| selection.get(key).and_then(Value::as_str);
        let lookup = RouteLookup {
            owner_user_id: task.identity.owner_user_id,
            tenant_id: field("tenantId").unwrap_or_default().to_owned(),
            model_id: task.model.clone(),
            creator_id: field("creatorId").map(str::to_owned),
            offering_id: field("offeringId").map(str::to_owned),
            preferred_provider_id: field("preferredProviderId").map(str::to_owned),
            deployment_id: None,
        };
        let client =
            self.config
                .storage_client
                .as_ref()
                .ok_or_else(|| HostError::LaunchFailed {
                    detail: "Headless model routing requires configured storage.".into(),
                })?;
        let config = self.model_routing_config_dir();
        let oauth = self
            .oauth_manager_for_owner(task.identity.owner_user_id)
            .unwrap_or_else(|| {
                OAuthTokenManager::new(
                    Arc::new(Arc::clone(client)),
                    Arc::new(RustlsOAuthRefreshTransport {
                        web_config: Default::default(),
                    }),
                    SecretKeySource::ConfigDir(config.clone()),
                )
            });
        let resolver = StorageProviderResolver::for_storage_client(Arc::clone(client), config)
            .with_oauth_manager(oauth);
        let resolved =
            resolver
                .resolve_all(&lookup)
                .map_err(|error| HostError::InvalidRequest {
                    field: "model",
                    detail: format!("The owner's model route is unavailable ({}).", error.code()),
                })?;
        let max_tokens = provider
            .get("maxTokens")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0);
        let targets: Vec<_> = resolved
            .into_iter()
            .filter(|route| field("providerId").is_none_or(|id| route.provider_id == id))
            .filter(|route| {
                lookup.creator_id.as_ref().is_none_or(|creator| {
                    route.creator_id == *creator && route.logical_model_id == lookup.model_id
                })
            })
            .map(|route| {
                let mut target = WireEndpointTarget::from_resolved(route, 4096);
                if let Some(max_tokens) = max_tokens {
                    target.max_tokens = max_tokens;
                }
                target
            })
            .collect();
        if targets.is_empty() {
            return Err(HostError::InvalidRequest {
                field: "model",
                detail: "The selected identity has no authorized model route.".into(),
            });
        }
        Ok(targets)
    }
}
