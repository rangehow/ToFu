//! Standalone pure-Rust engine for ToFu business domains:
//! `pdf_parser`, `billing`, `goal_runs`, `tofu_agent`, `automations`, `conv_ref`, and `myday`.
//!
//! Zero CPython / `libpython` linkage, `#![forbid(unsafe_code)]`, and zero
//! hardware-derived worker caps (Design Principle 3).

#![forbid(unsafe_code)]

pub mod automations;
pub mod billing;
pub mod conv_ref;
pub mod error;
pub mod goal_runs;
pub mod myday;
pub mod pdf_parser;
pub mod rpc;
pub mod schema;
pub mod tofu_agent;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROTOCOL_VERSION: u32 = 1;

#[cfg(test)]
mod tests {
    use serde_json::{json, Number, Value};

    use crate::rpc::{dispatch_op, registered_ops, RpcState};
    use crate::schema::{canonical_json_utf8, format_py_float};
    use crate::PROTOCOL_VERSION;

    fn fmt_f(f: f64) -> String {
        let n = Number::from_f64(f).expect("finite f64");
        format_py_float(f, &n).expect("format")
    }

    #[test]
    fn meta_ops_and_registered_prefixes() {
        let mut state = RpcState::new();

        let ver = dispatch_op(&mut state, "version", &json!({})).expect("version");
        assert_eq!(ver["crate"], "tofu-business-domains");
        assert_eq!(ver["protocol_version"], PROTOCOL_VERSION);

        let ping = dispatch_op(&mut state, "ping", &json!({})).expect("ping");
        assert_eq!(ping["pong"], true);
        assert!(ping["pid"].as_u64().unwrap_or(0) > 0);

        let ops = registered_ops();
        assert!(ops.len() >= 290, "expected >= 290 ops, got {}", ops.len());
        for prefix in [
            "pdf_", "bill_", "goal_", "agent_", "auto_", "convref_", "myday_",
        ] {
            assert!(
                ops.iter().any(|op| op.starts_with(prefix)),
                "missing ops for prefix {prefix}"
            );
        }

        let err = dispatch_op(&mut state, "nonexistent_op", &json!({})).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
    }

    #[test]
    fn canonical_json_matches_python_float_formatting() {
        assert_eq!(fmt_f(1e-9), "1e-09");
        assert_eq!(fmt_f(1e20), "1e+20");
        assert_eq!(fmt_f(-0.0), "-0.0");
        assert_eq!(fmt_f(0.0), "0.0");
        assert_eq!(fmt_f(42.5), "42.5");

        let text = canonical_json_utf8(&json!({"z": 1e-9, "a": "你好"})).expect("canonical");
        assert_eq!(text, "{\"a\":\"你好\",\"z\":1e-09}");
    }

    #[test]
    fn pdf_parser_domain_ops() {
        let mut state = RpcState::new();
        let cleaned = dispatch_op(
            &mut state,
            "pdf_cleanup_markdown",
            &json!({"md_text": "Hello\n\n\n\n**bold**"}),
        )
        .expect("cleanup");
        assert_eq!(cleaned, json!("Hello\n\n**bold**"));

        let fam = dispatch_op(
            &mut state,
            "pdf_render_family_key",
            &json!({"name": "Helvetica Bold Italic"}),
        )
        .expect("family_key");
        assert_eq!(fam, json!("helvetica"));
    }

    #[test]
    fn billing_domain_ops_and_typed_errors() {
        let mut state = RpcState::new();
        let formatted = dispatch_op(
            &mut state,
            "bill_cost_display",
            &json!({"kind": "format_credits", "micro": 1_500_000, "precision": 2}),
        )
        .expect("format_credits");
        assert_eq!(formatted, json!("1.50"));

        let sid = dispatch_op(
            &mut state,
            "bill_stable_id",
            &json!({"prefix": "ord_", "parts": ["a", "b"]}),
        )
        .expect("stable_id");
        let s = sid.as_str().expect("string");
        assert!(s.starts_with("ord_") && s.len() == 36);

        let err = dispatch_op(
            &mut state,
            "bill_pricing_validate_margin",
            &json!({"margin": "not-a-number"}),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "PricingError");
    }

    #[test]
    fn goal_runs_domain_ops() {
        let mut state = RpcState::new();
        let oid = dispatch_op(
            &mut state,
            "goal_orchestration_id",
            &json!({"conversation_id": "conv-123"}),
        )
        .expect("orchestration_id");
        assert_eq!(oid, json!("chat-goal:conv-123"));

        let valid = dispatch_op(
            &mut state,
            "goal_is_valid_transition",
            &json!({"status": "completed", "reason": "objective_verified"}),
        )
        .expect("valid transition");
        assert_eq!(valid, json!(true));

        let invalid = dispatch_op(
            &mut state,
            "goal_is_valid_transition",
            &json!({"status": "completed", "reason": "unknown_reason"}),
        )
        .expect("invalid transition");
        assert_eq!(invalid, json!(false));
    }

    #[test]
    fn tofu_agent_domain_ops_and_errors() {
        let mut state = RpcState::new();
        assert_eq!(
            dispatch_op(
                &mut state,
                "agent_server_is_loopback",
                &json!({"value": "127.0.0.1"}),
            )
            .expect("loopback"),
            json!(true)
        );
        assert_eq!(
            dispatch_op(
                &mut state,
                "agent_server_is_loopback",
                &json!({"value": "example.com"}),
            )
            .expect("non-loopback"),
            json!(false)
        );

        let hint = dispatch_op(
            &mut state,
            "agent_secret_hint",
            &json!({"value": "sk-0123456789abcdef9999"}),
        )
        .expect("secret_hint");
        assert!(!hint.as_str().unwrap_or("").is_empty());

        let err = dispatch_op(
            &mut state,
            "agent_validate_secrets",
            &json!({"document": {}, "credential_secrets": "bad"}),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "AgentConfigurationError");
    }

    #[test]
    fn automations_domain_ops() {
        let mut state = RpcState::new();
        let schema = dispatch_op(&mut state, "auto_definition_schema", &json!({}))
            .expect("definition schema");
        assert!(schema.is_object());
        assert!(schema.get("$defs").is_some());

        let valid_ctx = dispatch_op(
            &mut state,
            "auto_task_started_context_is_valid",
            &json!({"value": {"conversationId": "c1"}}),
        )
        .expect("context check");
        assert!(valid_ctx.is_boolean());
    }

    #[test]
    fn conv_ref_domain_ops() {
        let mut state = RpcState::new();
        let trunc = dispatch_op(
            &mut state,
            "convref_truncate",
            &json!({"text": "abcdefghijklmnopqrstuvwxyz", "max_len": 10}),
        )
        .expect("truncate");
        assert_eq!(trunc, json!("abcdefghij..."));

        let validated = dispatch_op(
            &mut state,
            "convref_validate_list_params",
            &json!({"keyword": "rust", "limit": 15, "scope": "auto"}),
        )
        .expect("validate_list_params");
        assert_eq!(validated["limit"], json!(15));
    }

    #[test]
    fn myday_domain_ops() {
        let mut state = RpcState::new();
        let info = dispatch_op(&mut state, "myday_contract_info", &json!({})).expect("info");
        assert!(info.get("contract").and_then(Value::as_object).is_some());

        let norm = dispatch_op(
            &mut state,
            "myday_normalized_text",
            &json!({"text": "  Ship   Rust  Cutover  "}),
        )
        .expect("normalized_text");
        assert_eq!(norm, json!("shiprustcutover"));

        let err = dispatch_op(
            &mut state,
            "myday_validate",
            &json!({"name": "GoalCreateRequest", "value": {}}),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "ValueError");
    }
}
