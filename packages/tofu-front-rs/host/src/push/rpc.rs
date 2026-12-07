//! The control-RPC lane boundary on `/api/push`.
//!
//! Every inbound frame is offered to the RPC lane first, and only frames it
//! declines reach the push action handler. Responses go through
//! [`SocketHandle::enqueue_rpc`], the priority lane after pongs and before
//! events (`PushClient.enqueue_rpc`).

use crate::push::client::PushClient;
use crate::push::hub::SocketId;
use serde_json::Value;
use std::sync::Arc;

/// One admitted socket as the RPC lane sees it.
#[derive(Clone)]
pub struct SocketHandle {
    pub id: SocketId,
    pub user_id: String,
    pub req_id: String,
    client: Arc<PushClient>,
}

impl SocketHandle {
    pub(crate) fn new(id: SocketId, client: Arc<PushClient>) -> Self {
        Self {
            id,
            user_id: client.user_id.clone(),
            req_id: client.req_id.clone(),
            client,
        }
    }

    /// Queue one encoded response; `false` once the socket disconnected.
    pub fn enqueue_rpc(&self, text: Arc<str>) -> bool {
        self.client.enqueue_rpc(text)
    }

    pub(crate) fn enqueue_control(&self, text: Arc<str>) {
        self.client.enqueue_control(text);
    }
}

pub trait RpcLane: Send + Sync {
    /// Consume one inbound frame; `false` hands it to the push actions.
    fn receive(&self, socket: &SocketHandle, frame: &Value) -> bool;
    /// The socket ended; cancel and release what it owns.
    fn close(&self, socket: &SocketHandle);
}
