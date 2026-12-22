//! Remote node Headless Chromium CDP execution (`node_browser_exec`) and
//! browser availability probe for Resource Fabric `interactionFacts`.
//!
//! Reuses `tofu_browser::cdp_backend::HeadlessCdpBackend` (zero-port FD 3/4 pipe,
//! strictly lazy spawn on first command, zero idle Chromium processes).

use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use tofu_browser::cdp_backend::HeadlessCdpBackend;
use tofu_browser::cdp_pipe::CancelSignal;
use tofu_browser::generated_command_timeouts::extension_command_timeout;

/// Node-local owner bucket for remote headless CDP sessions (isolated per
/// requested `session_owner`, defaulting to 0).
fn node_browser_backend() -> &'static Arc<HeadlessCdpBackend> {
    static BACKEND: OnceLock<Arc<HeadlessCdpBackend>> = OnceLock::new();
    BACKEND.get_or_init(|| Arc::new(HeadlessCdpBackend::new(PathBuf::from("."))))
}

/// Probe once lazily whether this node has a working Chromium/Chrome binary
/// for headless CDP browser execution (cached in `OnceLock`).
pub(crate) fn chromium_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| node_browser_backend().is_available())
}

/// Execute one `tofu-browser` CDP command locally on this paired node.
///
/// Params shape:
/// ```json
/// {
///   "command": "page_snapshot",
///   "params": { "format": "compact" },
///   "owner": 1
/// }
/// ```
pub(crate) fn exec(params: &Value) -> Value {
    let command = params
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if command.is_empty() {
        return json!({ "error": "node_browser_exec requires non-empty 'command'" });
    }
    let owner = params.get("owner").and_then(Value::as_u64).unwrap_or(0);
    if command == "close_all" {
        node_browser_backend().close_owner(owner);
        return json!({ "ok": true, "closed": true, "owner": owner });
    }
    if command == "status" {
        let backend = node_browser_backend();
        return json!({
            "ok": true,
            "available": backend.is_available(),
            "active": backend.has_active_session(owner),
            "pid": backend.active_pid(owner),
            "capabilities": tofu_browser::cdp_backend::HEADLESS_CAPABILITIES,
        });
    }
    let cmd_params = params.get("params").cloned().unwrap_or_else(|| json!({}));
    let deadline = Instant::now() + extension_command_timeout(command);
    let cancel = CancelSignal::new();
    match node_browser_backend().execute(owner, command, &cmd_params, deadline, &cancel) {
        Ok(result) => json!({ "ok": true, "result": result }),
        Err(err) => json!({ "error": format!("{err:?}") }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_browser_exec_status_and_validation() {
        let missing = exec(&json!({}));
        assert!(missing["error"].is_string());

        let status = exec(&json!({"command": "status"}));
        assert_eq!(status["ok"], true);
        assert!(status["capabilities"].is_array());
    }
}
