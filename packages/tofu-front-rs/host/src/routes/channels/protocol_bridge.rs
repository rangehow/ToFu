//! Runtime bridge connecting `tofu_channels_router::channels::protocol_host::StdioAdapterHost`
//! to `tofu-front-host`'s canonical `inbound_delivery` and outbox P4 reconciliation.
//!
//! Translates:
//! - Adapter -> Core `events` -> `inbound_delivery::ingest_bot_batch` (blocking on
//!   durability before returning `EventBatchAck`, per P2/C1).
//! - Adapter -> Core `health` -> `set_account_status_if_matches`.
//! - Core -> Adapter `send` -> `Receipt` -> `SendOutcome`.
//! - Core -> Adapter `lookup` / `history` -> P4 Rung 1 & Rung 2 reconciliation for
//!   `unknown` outbox items (eliminating blind resend).

use std::sync::Arc;

use serde_json::{json, Value};
use tokio::runtime::Handle;

use tofu_channels_router::channels::protocol_host::{
    EventAckItem, EventBatch, EventBatchAck, Health, HistoryQuery, LookupQuery, OutboundIntent,
    OutboundPart, ProtocolCallbacks, Receipt, ReceiptStatus, StdioAdapterConfig, StdioAdapterHost,
    ThreadRef,
};
use tofu_channels_router::RpcError;

use crate::routes::NativeRoutes;

use super::inbound_delivery::{
    ingest_bot_batch, set_account_status_if_matches, InboundMessage, SendOutcome,
};

struct HostProtocolCallbacks {
    routes: Arc<NativeRoutes>,
    runtime: Handle,
    owner: i64,
    channel: String,
    account_key: String,
    binding: Value,
}

impl ProtocolCallbacks for HostProtocolCallbacks {
    fn on_events(&self, batch: EventBatch) -> Result<EventBatchAck, RpcError> {
        let mut messages: Vec<InboundMessage> = Vec::with_capacity(batch.events.len());
        let mut results: Vec<EventAckItem> = Vec::with_capacity(batch.events.len());
        for ev in &batch.events {
            let text = ev
                .parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n");
            messages.push(InboundMessage {
                channel: self.channel.clone(),
                kind: ev.thread.kind.clone(),
                peer: ev.thread.id.clone(),
                sender_id: ev.sender.id.clone(),
                sender_name: ev
                    .sender
                    .name
                    .clone()
                    .unwrap_or_else(|| ev.sender.id.clone()),
                sender_kind: ev.sender.kind.clone(),
                message_id: ev.message.id.clone(),
                text,
                title: ev
                    .thread
                    .title
                    .clone()
                    .unwrap_or_else(|| ev.thread.id.clone()),
                sent_at_ms: ev
                    .message
                    .time_ms
                    .unwrap_or_else(crate::routes::now_millis),
                reply: json!({}),
                mentioned_ids: Vec::new(),
                mentions_all: false,
                quote_message_id: ev
                    .target
                    .as_ref()
                    .map(|t| t.message_id.clone())
                    .unwrap_or_default(),
                quoted: Value::Null,
                media: Vec::new(),
            });
            results.push(EventAckItem {
                event_id: ev.event_id.clone(),
                outcome: "stored".to_owned(),
            });
        }
        if !messages.is_empty() {
            self.runtime
                .block_on(ingest_bot_batch(
                    &self.routes,
                    self.owner,
                    &self.channel,
                    &messages,
                    None,
                ))
                .map_err(|err| RpcError::protocol(-32603, err, None))?;
        }
        Ok(EventBatchAck { results })
    }

    fn on_health(&self, health: Health) {
        let connected = health.state == "connected";
        let detail = health.detail.unwrap_or_default();
        self.runtime.block_on(set_account_status_if_matches(
            &self.routes.store,
            &self.account_key,
            Some(&self.binding),
            &health.state,
            &detail,
            connected,
        ));
    }
}

/// Async-friendly wrapper around a live out-of-process `channel_protocol_v1` adapter.
#[derive(Clone)]
pub struct ProtocolAdapterHandle {
    inner: Arc<StdioAdapterHost>,
}

impl std::fmt::Debug for ProtocolAdapterHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProtocolAdapterHandle")
            .field("channel", &self.inner.capabilities().channel)
            .finish()
    }
}

impl ProtocolAdapterHandle {
    pub async fn spawn(
        routes: Arc<NativeRoutes>,
        owner: i64,
        binding: Value,
        config: StdioAdapterConfig,
    ) -> Result<Self, RpcError> {
        let runtime = Handle::current();
        let channel = config.channel.clone();
        let account_key = format!("u{owner}/account/{channel}");
        let callbacks = Arc::new(HostProtocolCallbacks {
            routes,
            runtime,
            owner,
            channel,
            account_key,
            binding,
        });
        let host = crate::spawn_blocking(move || StdioAdapterHost::spawn(config, callbacks))
            .await
            .map_err(|err| RpcError::protocol(-32603, format!("Adapter spawn join failed: {err}"), None))??;
        Ok(Self {
            inner: Arc::new(host),
        })
    }

    pub async fn start(&self, checkpoint: Option<Value>) -> Result<(), RpcError> {
        let inner = Arc::clone(&self.inner);
        crate::spawn_blocking(move || inner.start(checkpoint))
            .await
            .map_err(|err| RpcError::protocol(-32603, format!("Adapter start join failed: {err}"), None))?
    }

    pub async fn send_text(
        &self,
        kind: &str,
        peer: &str,
        text: &str,
        format: &str,
        marker: &str,
    ) -> SendOutcome {
        let inner = Arc::clone(&self.inner);
        let identity = inner
            .capabilities()
            .identities
            .keys()
            .next()
            .cloned()
            .unwrap_or_else(|| "bot".to_owned());
        let intent = OutboundIntent {
            intent_id: marker.to_owned(),
            idempotency_key: marker.to_owned(),
            thread: ThreadRef {
                kind: kind.to_owned(),
                id: peer.to_owned(),
                title: None,
            },
            identity,
            reply_to: None,
            part: OutboundPart::Text {
                format: format.to_owned(),
                text: text.to_owned(),
            },
        };
        let receipt = match crate::spawn_blocking(move || inner.send(&intent)).await {
            Ok(r) => r,
            Err(err) => {
                return SendOutcome::Unknown {
                    detail: format!("Protocol adapter send worker interrupted: {err}"),
                };
            }
        };
        receipt_to_send_outcome(receipt)
    }

    /// P4 Rung 1 & Rung 2 reconciliation for an `unknown` outbox item:
    /// asks the adapter via `lookup` (if declared) or `history` (if declared)
    /// whether `item_id` actually landed on the remote platform.
    /// Returns `Some(platform_message_id)` ONLY when positive delivery proof is found.
    pub async fn reconcile_unknown(
        &self,
        kind: &str,
        peer: &str,
        item_id: &str,
        attempted_at_ms: i64,
    ) -> Option<String> {
        let inner = Arc::clone(&self.inner);
        let caps = inner.capabilities().clone();
        let identity = caps
            .identities
            .keys()
            .next()
            .cloned()
            .unwrap_or_else(|| "bot".to_owned());

        // Rung 1: `outbound.lookup`
        if caps.outbound.lookup {
            let lookup_inner = Arc::clone(&inner);
            let query = LookupQuery {
                intent_id: item_id.to_owned(),
                idempotency_key: item_id.to_owned(),
                thread: ThreadRef {
                    kind: kind.to_owned(),
                    id: peer.to_owned(),
                    title: None,
                },
                identity: identity.clone(),
                attempted_at_ms,
                client_id: Some(item_id.to_owned()),
            };
            if let Ok(Ok(res)) = crate::spawn_blocking(move || lookup_inner.lookup(&query)).await {
                if res.found {
                    return Some(res.platform_message_id.unwrap_or_default());
                }
            }
        }

        // Rung 2: `history.read`
        if caps.history.read {
            let hist_inner = Arc::clone(&inner);
            let query = HistoryQuery {
                thread: ThreadRef {
                    kind: kind.to_owned(),
                    id: peer.to_owned(),
                    title: None,
                },
                after_seq: None,
                from_seq: None,
                since_ms: Some(attempted_at_ms.saturating_sub(60_000)),
            };
            if let Ok(Ok(page)) = crate::spawn_blocking(move || hist_inner.history(&query)).await {
                for ev in page.events {
                    let marker_hit = ev
                        .echo
                        .as_ref()
                        .and_then(|e| e.marker.as_deref())
                        == Some(item_id);
                    let cid_hit = ev.message.client_id.as_deref() == Some(item_id);
                    if marker_hit || cid_hit {
                        return Some(ev.message.id);
                    }
                }
            }
        }
        None
    }
}

pub fn receipt_to_send_outcome(receipt: Receipt) -> SendOutcome {
    let detail = receipt.detail.unwrap_or_default();
    let code = receipt.code.unwrap_or_else(|| "unknown".to_owned());
    match receipt.status {
        ReceiptStatus::Sent | ReceiptStatus::Accepted => SendOutcome::Sent {
            external_id: receipt.platform_message_id.unwrap_or_default(),
            updated_reply: None,
        },
        ReceiptStatus::Deferred => SendOutcome::Deferred {
            code: if code == "rate_limited" {
                "rate_limited".to_owned()
            } else {
                "not_connected".to_owned()
            },
            retry_after_ms: receipt.retry_after_ms,
            detail,
        },
        ReceiptStatus::Failed => {
            if code == "auth_failed" {
                SendOutcome::AuthFailed { detail }
            } else {
                SendOutcome::Failed { code, detail }
            }
        }
        ReceiptStatus::Unknown => SendOutcome::Unknown { detail },
    }
}
