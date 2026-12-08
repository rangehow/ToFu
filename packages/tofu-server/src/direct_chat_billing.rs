//! Admit and settle the wallet hold for the front host's native direct chat relay.

use std::sync::Arc;

use crate::execution_host::direct_billing::{
    DirectRequestAdmission, DirectRequestBilling, DirectRequestRecovery,
};
use http::StatusCode;
use serde_json::{json, Value};
use tofu_core_rs::engine::provider_routing::ProviderDialect;
use tofu_front_host::routes::execution::{
    direct_model_pricing::direct_chat_request_owner, DirectChatAdmission, DirectChatSettlement,
    TaskExecutionFailure,
};
use tofu_storage_client::StorageV2Client;

use crate::direct_model_price::DirectModelPrice;

struct AdmittedChat {
    client: Arc<StorageV2Client>,
    request: DirectChatAdmission,
    price: DirectModelPrice,
    held_micro: i64,
    dialect: ProviderDialect,
    rates: [f64; 4],
}

pub(crate) fn admit(
    client: Option<Arc<StorageV2Client>>,
    request: DirectChatAdmission,
) -> Result<Box<dyn DirectChatSettlement>, TaskExecutionFailure> {
    admit_exchange(client, request, ProviderDialect::Chat, None)
}

pub(crate) fn admit_headless(
    client: Arc<StorageV2Client>,
    request: DirectChatAdmission,
    protocol: tofu_core_rs::engine::storage_v2::PaidHeadlessProtocol,
) -> Result<Box<dyn DirectChatSettlement>, TaskExecutionFailure> {
    use tofu_core_rs::engine::storage_v2::PaidHeadlessProtocol;
    let dialect = match protocol {
        PaidHeadlessProtocol::OpenAi => ProviderDialect::Chat,
        PaidHeadlessProtocol::Anthropic => ProviderDialect::Anthropic,
    };
    admit_exchange(Some(client), request, dialect, Some(dialect.as_str()))
}

fn admit_exchange(
    client: Option<Arc<StorageV2Client>>,
    request: DirectChatAdmission,
    dialect: ProviderDialect,
    protocol: Option<&str>,
) -> Result<Box<dyn DirectChatSettlement>, TaskExecutionFailure> {
    if direct_chat_request_owner(&request.request_id) != Some(request.owner) {
        return Err(unavailable());
    }
    let client = client.ok_or_else(unavailable)?;
    let scope = json!({
        "owner_user_id": request.owner,
        "tenant_id": request.price.tenant_label,
    });
    let authority = client
        .query("model_routing.get", scope.as_object(), None, None)
        .map_err(|_| unavailable())?;
    let terms = request
        .price
        .verified_terms_for_protocol(&authority, request.owner, protocol)
        .ok_or_else(unavailable)?;
    let offering = authority["document"]["offerings"]
        .as_array()
        .and_then(|offerings| {
            offerings
                .iter()
                .find(|offering| offering["offering_id"] == request.price.offering)
        })
        .ok_or_else(unavailable)?;
    let price =
        DirectModelPrice::from_offering(&offering["actual_pricing"]).ok_or_else(unavailable)?;
    let admitted = AdmittedChat {
        client,
        request,
        price,
        held_micro: terms.held_micro,
        dialect,
        rates: terms.rates,
    };
    let billing = admitted.billing();
    match billing
        .admit(
            &admitted.request.price.model,
            &admitted.request.price.provider,
        )
        .map_err(|_| unavailable())?
    {
        DirectRequestAdmission::Granted => Ok(Box::new(admitted)),
        DirectRequestAdmission::InsufficientFunds => Err(TaskExecutionFailure::new(
            StatusCode::PAYMENT_REQUIRED,
            "insufficient_funds",
            "Insufficient funds",
            "The wallet cannot cover this direct chat request.",
        )),
        DirectRequestAdmission::AlreadyAdmitted => {
            billing.recover().map_err(|_| unavailable())?;
            Err(TaskExecutionFailure::new(
                StatusCode::CONFLICT,
                "direct_chat_already_admitted",
                "Direct chat already admitted",
                "This request already has a provider admission.",
            ))
        }
    }
}

impl AdmittedChat {
    fn billing(&self) -> DirectRequestBilling<'_> {
        DirectRequestBilling::new(
            &self.client,
            self.request.owner,
            &self.request.wallet,
            &self.request.request_id,
            self.held_micro,
        )
    }
}

impl DirectChatSettlement for AdmittedChat {
    fn settle(self: Box<Self>, usage: Value) -> Result<(), TaskExecutionFailure> {
        let pending_usage = || {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "billing_pending_usage",
                "Direct chat usage pending",
                "The provider usage could not be verified against the wallet hold.",
            )
        };
        if self.dialect == ProviderDialect::Anthropic
            && [
                ("cache_read_input_tokens", self.rates[2]),
                ("cache_creation_input_tokens", self.rates[3]),
            ]
            .into_iter()
            .any(|(field, rate)| rate > 0.0 && usage[field].as_u64().is_none())
        {
            return Err(pending_usage());
        }
        let quote = self
            .price
            .quote(
                &self.request.price.model,
                &self.request.price.provider,
                &usage,
                self.request.price.margin,
                self.dialect,
            )
            .ok_or_else(pending_usage)?;
        let cost_micro = quote["cost_micro"]
            .as_i64()
            .filter(|cost| (0..=self.held_micro).contains(cost))
            .ok_or_else(pending_usage)?;
        let invoice = json!({
            "version": 1,
            "wallet_user_id": self.request.wallet,
            "owner_user_id": self.request.owner,
            "request_id": self.request.request_id,
            "reserved_micro": self.held_micro,
            "prepared_attempt_count": 1,
            "quotes": [quote],
            "cost_micro": cost_micro,
        });
        match self.billing().persist_and_settle(&invoice) {
            Ok(DirectRequestRecovery::Settled { cost_micro: paid }) if paid == cost_micro => Ok(()),
            _ => Err(TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "billing_pending_settlement",
                "Direct chat settlement pending",
                "The wallet did not acknowledge the final usage.",
            )),
        }
    }
}

fn unavailable() -> TaskExecutionFailure {
    TaskExecutionFailure::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "direct_chat_billing_unavailable",
        "Direct chat billing unavailable",
        "The native wallet owner cannot verify and admit this request.",
    )
}
