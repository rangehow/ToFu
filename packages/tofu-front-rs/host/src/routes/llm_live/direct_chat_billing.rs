//! Authenticated wallet admission and usage evidence for direct SSE requests.

use bytes::Bytes;
use http::{HeaderMap, StatusCode};
use serde_json::{json, Value};

use crate::auth::AuthContext;
use crate::routes::execution::{
    direct_model_pricing::{direct_chat_request_id, DirectModelPriceWitness},
    DirectChatAdmission, DirectChatSettlement, SharedTaskExecutionPort, TaskExecutionFailure,
};
use crate::routes::http_client::{PaidChatRoute, ResolvedProviderTarget};
use crate::routes::{billing, sha256_hex, NativeRoutes};

pub(super) fn enabled(routes: &NativeRoutes, auth: &AuthContext) -> bool {
    !auth.via_open_mode
        && !auth.account_user_id.is_empty()
        && billing::billing_enabled(&routes.data_dir())
}

pub(super) struct PreparedAdmission {
    execution: SharedTaskExecutionPort,
    request: DirectChatAdmission,
}

impl PreparedAdmission {
    pub(super) async fn admit(self) -> Result<Box<dyn DirectChatSettlement>, TaskExecutionFailure> {
        tokio::task::spawn_blocking(move || self.execution.admit_direct_chat(self.request))
            .await
            .map_err(|_| unavailable())?
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn prepare(
    routes: &NativeRoutes,
    auth: &AuthContext,
    owner: i64,
    tenant: &str,
    target: &ResolvedProviderTarget,
    offer: &PaidChatRoute,
    output_tokens: u64,
    headers: &HeaderMap,
    request_id: &str,
) -> Result<PreparedAdmission, TaskExecutionFailure> {
    let execution = routes.task_execution().cloned().ok_or_else(unavailable)?;
    let owner = u64::try_from(owner)
        .ok()
        .filter(|owner| *owner > 0)
        .ok_or_else(unavailable)?;
    let identity = if let Some(key) = headers.get("idempotency-key") {
        let key = key
            .to_str()
            .ok()
            .filter(|key| !key.trim().is_empty())
            .ok_or_else(|| {
                TaskExecutionFailure::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_idempotency_key",
                    "Invalid Idempotency-Key",
                    "The idempotency key must be nonempty text.",
                )
            })?;
        ["client", key]
    } else {
        ["request", request_id]
    };
    let wallet = auth.account_user_id.clone();
    let scope = json!([owner, tenant, wallet, identity]).to_string();
    let request = DirectChatAdmission {
        owner,
        wallet,
        request_id: direct_chat_request_id(owner, &sha256_hex(scope.as_bytes()))
            .ok_or_else(unavailable)?,
        price: DirectModelPriceWitness {
            revision: offer.revision,
            offering: offer.offering.clone(),
            deployment: offer.deployment.clone(),
            model: target.model_id.clone(),
            provider: target.provider_id.clone(),
            tenant_label: tenant.to_owned(),
            output_tokens,
            margin: billing::read_default_margin(&routes.data_dir()),
        },
    };
    Ok(PreparedAdmission { execution, request })
}

pub(super) fn unavailable() -> TaskExecutionFailure {
    TaskExecutionFailure::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "direct_chat_billing_unavailable",
        "Direct chat billing unavailable",
        "The native wallet owner cannot admit this request.",
    )
}

#[derive(Default)]
pub(super) struct StreamUsage {
    done: bool,
    value: Option<Value>,
    ambiguous: bool,
}

impl StreamUsage {
    pub(super) fn observe(&mut self, line: &str) {
        let Some(data) = line.trim().strip_prefix("data:").map(str::trim) else {
            return;
        };
        if data == "[DONE]" {
            self.done = true;
        } else if let Ok(event) = serde_json::from_str::<Value>(data) {
            if let Some(usage) = event.get("usage").filter(|usage| !usage.is_null()) {
                if self.done
                    || self
                        .value
                        .as_ref()
                        .is_some_and(|observed| observed != usage)
                {
                    self.ambiguous = true;
                } else if self.value.is_none() {
                    self.value = Some(usage.clone());
                }
            }
            if event.get("error").is_some_and(|error| !error.is_null()) {
                self.ambiguous = true;
            }
        }
    }

    pub(super) async fn finish(
        self,
        settlement: Box<dyn DirectChatSettlement>,
        completed: bool,
    ) -> Result<(), TaskExecutionFailure> {
        let Some(usage) = self
            .value
            .filter(|_| completed && self.done && !self.ambiguous)
        else {
            return Err(TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "billing_pending_usage",
                "Direct chat usage pending",
                "The upstream stream did not establish complete usage.",
            ));
        };
        tokio::task::spawn_blocking(move || settlement.settle(usage))
            .await
            .map_err(|_| {
                TaskExecutionFailure::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "billing_pending_settlement",
                    "Direct chat settlement pending",
                    "The wallet settlement acknowledgement is unavailable.",
                )
            })?
    }
}

pub(super) fn error_event(failure: &TaskExecutionFailure) -> Bytes {
    Bytes::from(format!(
        "data: {}\n\n",
        json!({"error": {"code": failure.code, "message": failure.detail}}),
    ))
}
