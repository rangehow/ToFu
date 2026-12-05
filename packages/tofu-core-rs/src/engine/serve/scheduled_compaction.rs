//! Claim and retire a scheduled working-view request through its storage authority.

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::scheduled_compaction::{MarkerClaim, CLAIM, NAMESPACE};
use tofu_storage_client::StorageV2Client;
use tofu_turn_lifecycle::diagnostic::scheduled_compaction_key;

use crate::engine::context::{ContextBudgetConfig, ScheduledSummary, ScheduledSummarySource};
use crate::engine::ports::ProviderPort;
use crate::engine::provider_routing::ModelRoutingStore;
use crate::engine::storage_v2::{StorageIdentity, WorkerClaim};

pub(super) struct Quote {
    pub(super) budget: ContextBudgetConfig,
    pub(super) revision: u64,
    pub(super) tenant: String,
}

pub(super) struct Scope<'a> {
    client: &'a Arc<StorageV2Client>,
    identity: &'a StorageIdentity,
    worker: &'a WorkerClaim,
    summary: Option<(&'a Quote, &'a dyn ProviderPort)>,
    inherited: Option<String>,
    claimed: Mutex<Option<Marker>>,
}

impl<'a> Scope<'a> {
    pub(super) fn new(
        client: &'a Arc<StorageV2Client>,
        identity: &'a StorageIdentity,
        worker: &'a WorkerClaim,
        summary: Option<(&'a Quote, &'a dyn ProviderPort)>,
        inherited: Option<String>,
    ) -> Option<Self> {
        (summary.is_some() || inherited.is_some()).then(|| Self {
            client,
            identity,
            worker,
            summary,
            inherited,
            claimed: Mutex::new(None),
        })
    }

    pub(super) fn into_claimed_marker(self) -> Option<Marker> {
        self.claimed
            .into_inner()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

impl ScheduledSummarySource for Scope<'_> {
    fn claim(&self) -> Option<ScheduledSummary<'_>> {
        let mut current = self
            .claimed
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if current.is_some() {
            return None;
        }
        let marker = Marker::read(self.client, self.identity)?;
        if self.inherited.as_deref() == Some(marker.request_id.as_str()) {
            marker.retire(self.client);
            return None;
        }
        let (quote, provider) = self.summary?;
        // The first reply stream can outlive its selected quote. Recheck the
        // exact owner catalog revision before authorizing another exchange.
        let catalog = self
            .client
            .get_authority(self.identity.owner_user_id, &quote.tenant)
            .ok()??;
        if catalog["revision"].as_u64() != Some(quote.revision) {
            return None;
        }
        let claimed = marker.claim(self.client, self.identity, self.worker)?;
        let request_id = claimed.request_id.clone();
        *current = Some(claimed);
        Some(ScheduledSummary {
            budget: quote.budget.clone(),
            provider,
            request_id,
            attempt_id: &self.identity.attempt_id,
        })
    }
}

pub(super) struct Marker {
    selector: Value,
    value: Value,
    version: u64,
    pub(super) request_id: String,
}

impl Marker {
    pub(super) fn read(client: &StorageV2Client, identity: &StorageIdentity) -> Option<Self> {
        let owner = i64::try_from(identity.owner_user_id).ok()?;
        let key = scheduled_compaction_key(&identity.conversation_id, owner);
        let selector = json!({
            "namespace":NAMESPACE, "key":key, "user_id":owner,
            "conversation_id":identity.conversation_id,
        });
        let row = client
            .query("record.get", selector.as_object(), None, None)
            .ok()?;
        let value = row.get("value")?;
        let request = value["requestId"].as_str()?;
        let version = row["version"].as_u64().filter(|version| *version > 0)?;
        if value["owner"] != owner
            || value["conversationId"] != identity.conversation_id
            || request.is_empty()
            || request.len() > 128
            || !request
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return None;
        }
        Some(Self {
            selector,
            value: value.clone(),
            version,
            request_id: request.to_owned(),
        })
    }

    pub(super) fn claim(
        self,
        client: &StorageV2Client,
        identity: &StorageIdentity,
        worker: &WorkerClaim,
    ) -> Option<Self> {
        let mut payload = self.witness();
        payload[CLAIM] = json!({
            "turn_id":identity.turn_id,"attempt_id":identity.attempt_id,"worker_claim":worker.to_json(),
        });
        let claim = MarkerClaim::parse(payload.as_object()?)?;
        let id = command_id("claim", &payload);
        let reply = client
            .command("record.put", payload.as_object(), Some(&id), None)
            .ok()?;
        let version = self.version.checked_add(1)?;
        if reply["version"].as_u64() != Some(version) || reply["key"] != self.selector["key"] {
            return None;
        }
        Some(Self {
            value: claim.claimed_value(),
            version,
            ..self
        })
    }

    pub(super) fn retire(self, client: &StorageV2Client) {
        let payload = self.witness();
        let id = command_id("retire", &payload);
        // The exact value/version protects a request recreated at version one.
        // A storage failure leaves the same witness available to the next Turn.
        let _ = client.command("record.delete", payload.as_object(), Some(&id), None);
    }

    fn witness(&self) -> Value {
        let mut payload = self.selector.clone();
        payload["expected_version"] = json!(self.version);
        payload["expected_value"] = self.value.clone();
        payload
    }
}

fn command_id(action: &str, payload: &Value) -> String {
    format!(
        "scheduled-compaction:{action}:{:x}",
        Sha256::digest(payload.to_string())
    )
}
