//! Browser HTTP routes relay to the existing authenticated execution control
//! listener in managed deployments. A failed relay never creates a local queue.
use std::{path::PathBuf, sync::Arc};

use serde_json::{json, Value};
use tofu_browser::bridge::{BridgePort, CookiePresence, CookiePresenceRequest, PollError};
use tofu_core_rs::engine::resident::{CommandControlClient, ControlEndpoint};

pub(crate) struct ResidentBrowserBridge(pub PathBuf);

impl ResidentBrowserBridge {
    fn call(&self, owner: u64, method: &str, body: Value) -> Result<Value, PollError> {
        let endpoint = ControlEndpoint::from_current_service_state(&self.0)
            .map_err(|_| PollError::Unavailable)?;
        CommandControlClient::call(&endpoint, method, "", owner, body, None).map_err(|error| {
            match error.code.as_str() {
                "browser_poll_too_large" => PollError::Oversized,
                "invalid_browser_poll" => PollError::Invalid,
                "browser_upgrade_required" => PollError::Upgrade,
                _ => PollError::Unavailable,
            }
        })
    }
}

impl BridgePort for ResidentBrowserBridge {
    fn cookie_presence(
        self: Arc<Self>,
        owner: u64,
        request: CookiePresenceRequest,
    ) -> Result<CookiePresence, PollError> {
        let result = self.call(owner, "browser_cookie_presence", request.to_wire())?;
        CookiePresence::from_wire(&result).ok_or(PollError::Unavailable)
    }

    fn poll(&self, owner: u64, body: &Value) -> Result<Value, PollError> {
        self.call(owner, "browser_poll", body.clone())
    }

    fn status(&self, owner: u64) -> Result<Value, PollError> {
        let status = self.call(owner, "browser_status", json!({}))?;
        if !status["clients"].is_array() || !status["pendingCommands"].is_u64() {
            return Err(PollError::Unavailable);
        }
        Ok(status)
    }
}
