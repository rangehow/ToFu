//! Authenticated wallet admission and usage evidence for direct SSE requests.

use bytes::Bytes;
use http::{HeaderMap, StatusCode};
use serde_json::{json, Value};
use tofu_contracts::headless_client_sqlite::{PaidProtocol, PaidRoute, TASK_PREFIX};

use crate::auth::AuthContext;
use crate::routes::execution::{
    direct_model_pricing::{direct_chat_request_id, DirectModelPriceWitness},
    DirectChatAdmission, DirectChatSettlement, SharedTaskExecutionPort, TaskExecutionFailure,
};
use crate::routes::http_client::{PaidChatRoute, ResolvedProviderTarget};
use crate::routes::{billing, sha256_hex, NativeRoutes};

pub(super) fn has_wallet(auth: &AuthContext) -> bool {
    !auth.via_open_mode && !auth.account_user_id.is_empty()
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
    let identity = request_identity(headers, request_id)?;
    let wallet = auth.account_user_id.clone();
    let scope = json!([owner, tenant, wallet, identity]).to_string();
    let request = DirectChatAdmission {
        owner,
        wallet,
        request_id: direct_chat_request_id(owner, &sha256_hex(scope.as_bytes()))
            .ok_or_else(unavailable)?,
        price: price_witness(routes, tenant, target, offer, output_tokens),
    };
    Ok(PreparedAdmission { execution, request })
}

pub(super) fn scoped_headless_birth(
    owner: i64,
    auth: &AuthContext,
    headers: &HeaderMap,
    storage_tenant: Option<u64>,
) -> Result<(String, String), TaskExecutionFailure> {
    let nonce = crate::routes::random_hex(16).map_err(|_| unavailable())?;
    let key = request_identity(headers, &nonce)?;
    let mut scope = vec![
        json!("headless-client-tools"),
        json!(owner),
        json!(auth.account_user_id),
        json!(auth.key_id),
        json!(key),
    ];
    if let Some(tenant) = storage_tenant {
        scope.push(json!(tenant));
    }
    let digest = sha256_hex(Value::Array(scope).to_string().as_bytes());
    Ok((format!("{TASK_PREFIX}{}", &digest[..24]), nonce))
}

pub(super) fn paid_headless_route(
    routes: &NativeRoutes,
    auth: &AuthContext,
    owner: i64,
    target: &ResolvedProviderTarget,
    offer: &PaidChatRoute,
    output_tokens: u64,
    storage_tenant: Option<u64>,
) -> Option<PaidRoute> {
    let owner = u64::try_from(owner).ok().filter(|owner| *owner > 0)?;
    let protocol = match target.protocol.as_str() {
        "openai" => PaidProtocol::OpenAi,
        "anthropic" => PaidProtocol::Anthropic,
        _ => return None,
    };
    Some(PaidRoute {
        owner,
        wallet: auth.account_user_id.clone(),
        storage_tenant,
        protocol,
        price: price_witness(routes, "", target, offer, output_tokens),
    })
}

fn request_identity<'a>(
    headers: &'a HeaderMap,
    fallback: &'a str,
) -> Result<[&'a str; 2], TaskExecutionFailure> {
    let Some(key) = headers.get("idempotency-key") else {
        return Ok(["request", fallback]);
    };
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
    Ok(["client", key])
}

fn price_witness(
    routes: &NativeRoutes,
    tenant: &str,
    target: &ResolvedProviderTarget,
    offer: &PaidChatRoute,
    output_tokens: u64,
) -> DirectModelPriceWitness {
    DirectModelPriceWitness {
        revision: offer.revision,
        offering: offer.offering.clone(),
        deployment: offer.deployment.clone(),
        model: target.model_id.clone(),
        provider: target.provider_id.clone(),
        tenant_label: tenant.to_owned(),
        output_tokens,
        margin: billing::read_default_margin(&routes.data_dir()),
    }
}

pub(super) fn unavailable() -> TaskExecutionFailure {
    TaskExecutionFailure::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "direct_chat_billing_unavailable",
        "Direct chat billing unavailable",
        "The native wallet owner cannot admit this request.",
    )
}

pub(super) async fn settle_stream_usage(
    settlement: Box<dyn DirectChatSettlement>,
    usage: Option<Value>,
) -> Result<(), TaskExecutionFailure> {
    let usage = usage.ok_or_else(|| {
        TaskExecutionFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "billing_pending_usage",
            "Direct chat usage pending",
            "The upstream stream did not establish complete usage.",
        )
    })?;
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

pub(super) fn error_event(failure: &TaskExecutionFailure) -> Bytes {
    Bytes::from(format!(
        "data: {}\n\n",
        json!({"error": {"code": failure.code, "message": failure.detail}}),
    ))
}
