//! Headless client tools use the resident Session with the task-result store.
//! There is no saved-conversation or built-in-tool authority in these ports.

use super::*;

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
        let tools = ClientOnlyToolPort::new(
            Arc::clone(&self.command_registry),
            task.identity.owner_user_id,
            &task.identity.task_id,
            specs,
        )
        .map_err(|detail| HostError::InvalidRequest {
            field: "tools",
            detail,
        })?;
        Ok(EnginePorts {
            provider: match routed.context["headlessRoute"].as_object() {
                Some(selection) => self.owner_routed_provider(client, &routed, selection)?,
                None => self.provider(&routed)?,
            },
            tools: Arc::new(tools),
            store: Arc::new(store),
            redactor: self.redactor(),
        })
    }

    fn owner_routed_provider(
        &self,
        client: &Arc<StorageV2Client>,
        task: &StartRequest,
        selection: &serde_json::Map<String, Value>,
    ) -> Result<Arc<dyn tofu_core_rs::engine::ports::ProviderPort>, HostError> {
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
        let config = config_dir(&self.config.data_root);
        let oauth = OAuthTokenManager::new(
            Arc::new(Arc::clone(client)),
            Arc::new(RustlsOAuthRefreshTransport {
                web_config: Default::default(),
            }),
            SecretKeySource::ConfigDir(config.clone()),
        );
        let resolver = StorageProviderResolver::for_storage_client(Arc::clone(client), config)
            .with_oauth_manager(oauth);
        let resolved =
            resolver
                .resolve_all(&lookup)
                .map_err(|error| HostError::InvalidRequest {
                    field: "model",
                    detail: format!("The owner's model route is unavailable ({}).", error.code()),
                })?;
        let provider = task.context["provider"]
            .as_object()
            .expect("validated tool and provider config");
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
        self.streaming_provider(task, provider, [(task.model.clone(), targets)].into())
    }
}
