//! Pure-Rust OAuth engine for Tofu (`tofu-oauth`).
//!
//! Zero CPython / `libpython` dependency (`crate-type = ["rlib"]` + `tofu-oauth-cli`).
//! Embeddable directly by `tofu-front-host` and `tofu-engine`, and invoked by Python
//! edges via `tofu-oauth-cli jsonl`.

pub mod account_usage;
pub mod accounts;
pub mod antigravity;
pub mod cloaking;
pub mod codex_catalog;
pub mod codex_native;
pub mod codex_usage;
pub mod error;
pub mod flow_manager;
pub mod json_util;
pub mod jwt;
pub mod pkce;
pub mod plan_usage;
pub mod providers;
pub mod routing_sync;
pub mod rpc;
pub mod subscriptions;
pub mod token_store;

#[cfg(test)]
mod integration_tests {
    use serde_json::json;

    use crate::rpc::{dispatch_op, RpcState};

    #[test]
    fn rpc_roundtrip_covers_core_oauth_domains() {
        let mut state = RpcState::new();

        let ver = dispatch_op(&mut state, "version", &json!({})).unwrap();
        assert_eq!(ver["crate"], "tofu-oauth");
        assert_eq!(ver["libpython"], false);

        let pkce = dispatch_op(&mut state, "generate_pkce_codes", &json!({})).unwrap();
        let ok = dispatch_op(
            &mut state,
            "verify_pkce_challenge",
            &json!({
                "code_verifier": pkce["code_verifier"],
                "code_challenge": pkce["code_challenge"],
            }),
        )
        .unwrap();
        assert_eq!(ok, json!(true));

        let claude_url = dispatch_op(
            &mut state,
            "claude_build_auth_url",
            &json!({"use_loopback": true}),
        )
        .unwrap();
        assert_eq!(claude_url["callback_port"], 54545);

        let redacted = dispatch_op(
            &mut state,
            "redact_secrets",
            &json!({"text": "Authorization: Bearer secret_token_1234567890"}),
        )
        .unwrap();
        assert_eq!(redacted, json!("Authorization: Bearer [REDACTED]"));

        let s1 = dispatch_op(
            &mut state,
            "claude_session_id_for_token",
            &json!({"token": "tok-a"}),
        )
        .unwrap();
        let s2 = dispatch_op(
            &mut state,
            "claude_session_id_for_token",
            &json!({"token": "tok-a"}),
        )
        .unwrap();
        assert_eq!(s1, s2);

        dispatch_op(
            &mut state,
            "turn_state_observe",
            &json!({"task_id": "t1", "value": "sticky-1"}),
        )
        .unwrap();
        let ts = dispatch_op(&mut state, "turn_state_get", &json!({"task_id": "t1"})).unwrap();
        assert_eq!(ts, json!("sticky-1"));
        dispatch_op(&mut state, "turn_state_release", &json!({"task_id": "t1"})).unwrap();
        let ts2 = dispatch_op(&mut state, "turn_state_get", &json!({"task_id": "t1"})).unwrap();
        assert_eq!(ts2, json!(""));
    }
}
