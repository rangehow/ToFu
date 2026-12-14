//! Authenticated SQL Sidecar transport for the shared typed storage client.
//! Only operations with verified owner scope and replay semantics are sent.

mod account_auth;
mod automation;
mod connector;
mod conversation_scope;
mod coordination_scope;
mod desktop_and_knowledge;
mod environments;
mod operation_catalog;
mod orchestration_chat;
mod request_dispatch;
mod research_scope;
#[cfg(test)]
mod tests;
mod trading;

use std::sync::OnceLock;

use serde_json::Value;

use crate::session::WireResponse;

pub(crate) use connector::SqlConnector;

pub(super) const COMPACTION_RESPONSE_NAMESPACE: &str = "conversation.manual_compaction.response.v1";
pub(super) const COMPACTION_REQUEST_PREFIX: &str = "manual-compact-";
pub(super) const SCHEDULED_COMPACTION_NAMESPACE: &str = "conversation.working_view_compaction.v1";

pub(super) fn wire_contract() -> &'static (String, usize) {
    static CONTRACT: OnceLock<(String, usize)> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        let document: Value =
            serde_json::from_str(include_str!("../../../../contracts/storage_v1_rpc.json"))
                .expect("SQL Sidecar contract is valid JSON");
        let protocol = document["protocol"]
            .as_str()
            .expect("Sidecar protocol")
            .into();
        let maximum = document["maximumFrameBytes"]
            .as_u64()
            .expect("Sidecar frame bound") as usize;
        (protocol, maximum)
    })
}

pub(crate) fn protocol() -> &'static str {
    &wire_contract().0
}

pub(super) fn refusal(code: &str, message: &'static str) -> WireResponse {
    WireResponse {
        status: 1,
        payload: Vec::new(),
        payload_value: None,
        error_code: Some(code.into()),
        error_message: Some(message.into()),
        retryable: false,
    }
}
