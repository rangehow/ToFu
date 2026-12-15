//! Pure-Rust channels and router domain engine for ToFu.
//!
//! Zero `libpython`, zero `unsafe`, zero CPU/RAM-sized worker caps.
//! Embeddable directly via the `tofu_channels_router` rlib.
#![forbid(unsafe_code)]

pub mod channels;
pub mod error;
pub mod router;
pub mod util;

pub use error::RpcError;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unknown_op_fails_closed_across_channels_and_router_dispatchers() {
        let router_err = router::dispatch("nonexistent.op", &json!({}))
            .expect_err("unknown router op fails closed");
        assert_eq!(router_err.error_type, "ValueError");
        assert_eq!(
            router_err.message,
            "unknown operation: router.nonexistent.op"
        );

        let channels_err = channels::dispatch("channels.nonexistent.op", &json!({}))
            .expect_err("unknown channels op fails closed");
        assert_eq!(channels_err.error_type, "ValueError");
        assert_eq!(
            channels_err.message,
            "unknown operation: channels.nonexistent.op"
        );
    }

    #[test]
    fn rpc_error_envelope_preserves_type_code_message_id_and_data() {
        let plain = RpcError::value("bad field");
        assert_eq!(
            plain.to_response_json(None),
            json!({
                "ok": false,
                "error_type": "ValueError",
                "error": "bad field",
            })
        );

        let chan = RpcError::channel("attachment_too_large", "file exceeds limit");
        assert_eq!(
            chan.to_response_json(Some(&json!("req-1"))),
            json!({
                "ok": false,
                "error_type": "ChannelError",
                "error": "file exceeds limit",
                "code": "attachment_too_large",
                "id": "req-1",
            })
        );

        let proto = RpcError::protocol(
            -32004,
            "No common channel protocol version",
            Some(json!({"supported": [1]})),
        );
        assert_eq!(
            proto.to_response_json(Some(&json!(42))),
            json!({
                "ok": false,
                "error_type": "ProtocolError",
                "error": "No common channel protocol version",
                "code": "-32004",
                "data": {"supported": [1]},
                "id": 42,
            })
        );

        assert_eq!(RpcError::key("'x'").error_type, "KeyError");
        assert_eq!(RpcError::permission("denied").error_type, "PermissionError");
        assert_eq!(RpcError::lookup("missing").error_type, "LookupError");
        assert_eq!(RpcError::runtime("boom").error_type, "RuntimeError");
        let deleg = RpcError::delegation_refused("not_authorized", "owner required");
        assert_eq!(deleg.error_type, "DelegationRefused");
        assert_eq!(deleg.code(), Some("not_authorized"));
        let fwd = RpcError::forward_refused("must quote owner");
        assert_eq!(fwd.error_type, "ForwardRefused");
        assert_eq!(fwd.code(), Some("owner_message_required"));
        let store = RpcError::storage("cas_mismatch", "stale version");
        assert_eq!(store.error_type, "StorageError");
        assert_eq!(store.code(), Some("cas_mismatch"));
    }

    #[test]
    fn channels_dispatch_scopes_dynamic_overrides_to_a_single_call() {
        // Synthetic channel + kind only accepted while `_overrides` is active on the call.
        let scoped = channels::dispatch(
            "channels.model.validate_thread_key",
            &json!({
                "channel": "custom_bot",
                "kind": "dm",
                "external_id": "12345",
                "_overrides": {
                    "channels": ["custom_bot"],
                    "bot_channels": [],
                    "kinds": {"custom_bot": ["dm"]},
                    "traits": {},
                },
            }),
        )
        .expect("override admits synthetic channel and kind");
        assert_eq!(scoped["channel"], json!("custom_bot"));
        assert_eq!(scoped["kind"], json!("dm"));
        assert_eq!(scoped["external_id"], json!("12345"));
        assert_eq!(scoped["str"], json!("custom_bot:dm:12345"));

        let after_err = channels::dispatch(
            "channels.model.validate_thread_key",
            &json!({
                "channel": "custom_bot",
                "kind": "dm",
                "external_id": "12345",
            }),
        )
        .expect_err("override must not leak after call completes");
        assert_eq!(after_err.error_type, "ChannelError");
        assert_eq!(after_err.code(), Some("invalid_thread"));
        assert_eq!(after_err.message, "Invalid channel thread key");
    }
}
