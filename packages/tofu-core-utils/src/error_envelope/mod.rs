//! Pure-Rust `error_envelope` domain module.
//!
//! Owns the bilingual title/hint catalogs, exception classification rules,
//! typed envelope construction/normalization, OpenAPI 3.1 schema generation,
//! JSON persistence/backcompat decoding, and executor startup-failure cause
//! translation.

mod build;
mod causes;
mod classify;
mod constants;
mod schema;
mod serde_ops;

use serde_json::Value;

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::rpc::RpcState;

pub const OP_NAMES: &[&str] = &[
    "ee_constants",
    "ee_classify_exception",
    "ee_is_host_thread_refusal",
    "ee_make_envelope",
    "ee_from_exception",
    "ee_normalize_envelope",
    "ee_bad_request_envelope",
    "ee_is_envelope",
    "ee_is_complete_envelope",
    "ee_schema",
    "ee_to_json",
    "ee_from_json",
    "ee_task_start_failure_cause",
];

pub fn dispatch(_state: &mut RpcState, op: &str, payload: &Value) -> CoreUtilsResult<Value> {
    match op {
        "ee_constants" => constants::op_constants(),
        "ee_classify_exception" => classify::op_classify_exception(payload),
        "ee_is_host_thread_refusal" => classify::op_is_host_thread_refusal(payload),
        "ee_make_envelope" => build::op_make_envelope(payload),
        "ee_from_exception" => build::op_from_exception(payload),
        "ee_normalize_envelope" => build::op_normalize_envelope(payload),
        "ee_bad_request_envelope" => build::op_bad_request_envelope(payload),
        "ee_is_envelope" => schema::op_is_envelope(payload),
        "ee_is_complete_envelope" => schema::op_is_complete_envelope(payload),
        "ee_schema" => schema::op_schema(),
        "ee_to_json" => serde_ops::op_to_json(payload),
        "ee_from_json" => serde_ops::op_from_json(payload),
        "ee_task_start_failure_cause" => causes::op_task_start_failure_cause(payload),
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown error_envelope op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashSet;

    #[test]
    fn constants_invariants_hold() {
        let kinds: HashSet<&str> = constants::KINDS.iter().copied().collect();
        let warning: HashSet<&str> = constants::WARNING_KINDS.iter().copied().collect();
        let retryable: HashSet<&str> = constants::RETRYABLE_KINDS.iter().copied().collect();
        let titles: HashSet<&str> = constants::TITLES.iter().map(|t| t.kind).collect();

        assert_eq!(kinds.len(), 40);
        assert_eq!(warning.len(), 27);
        assert_eq!(retryable.len(), 19);
        assert_eq!(titles.len(), 40);
        assert_eq!(kinds, titles);
        assert!(warning.is_subset(&kinds));
        assert!(retryable.is_subset(&kinds));

        let mut state = RpcState::new();
        let resp = dispatch(&mut state, "ee_constants", &json!({})).unwrap();
        assert_eq!(resp["titles"].as_object().unwrap().len(), 40);
        assert_eq!(resp["hints"].as_object().unwrap().len(), 16);
    }

    #[test]
    fn user_hints_name_only_live_native_entrypoints() {
        // Python entrypoints and helper modules were deleted in the Rust
        // retirement; a hint must never send an operator to a missing tool.
        const RETIRED: &[&str] = &[
            "serverctl.py",
            "python3 -m lib.",
            "scripts/engine_certify.py",
            ".venv/bin/python3",
            "lib.turn_lifecycle",
            "tofu.storage.",
        ];
        for entry in constants::TITLES {
            for (language, hint) in [("cn", entry.cn_hint), ("en", entry.en_hint)] {
                for retired in RETIRED {
                    assert!(
                        !hint.contains(retired),
                        "{} hint for `{}` still names retired entrypoint `{retired}`: {hint}",
                        language,
                        entry.kind
                    );
                }
            }
        }
        let storage = constants::lookup_title("storage_unavailable");
        assert!(storage.cn_hint.contains("tofu ctl restart"), "{}", storage.cn_hint);
        assert!(storage.en_hint.contains("tofu ctl restart"), "{}", storage.en_hint);
        let fence = constants::lookup_title("storage_fence");
        assert!(fence.cn_hint.contains("tofu ctl inspect-conversation"), "{}", fence.cn_hint);
        assert!(fence.en_hint.contains("tofu ctl inspect-conversation"), "{}", fence.en_hint);
    }

    #[test]
    fn make_envelope_defaults_i18n_and_overrides() {
        let mut state = RpcState::new();
        for kind in constants::KINDS {
            let res = dispatch(&mut state, "ee_make_envelope", &json!({ "kind": kind })).unwrap();
            assert!(!res["unknown_kind"].as_bool().unwrap());
            let env = &res["envelope"];
            assert_eq!(env["kind"], *kind);
            assert_eq!(env["titleKey"], format!("err.k.{kind}.title"));
            assert_eq!(env["hintKey"], format!("err.k.{kind}.hint"));
            assert!(!env["message"].as_str().unwrap().is_empty());
        }

        // Model suffix stays in legacy message while titleKey remains stable.
        let res = dispatch(
            &mut state,
            "ee_make_envelope",
            &json!({ "kind": "endpoint_unreachable", "model": "kimi-k3" }),
        )
        .unwrap();
        let env = &res["envelope"];
        assert!(env["message"]
            .as_str()
            .unwrap()
            .contains("（模型：kimi-k3）"));
        assert!(env["message"]
            .as_str()
            .unwrap()
            .contains("(model: kimi-k3)"));
        assert_eq!(env["titleKey"], "err.k.endpoint_unreachable.title");

        // Custom message/hint omit default keys; explicit hint_key is preserved.
        let custom = dispatch(
            &mut state,
            "ee_make_envelope",
            &json!({
                "kind": "invalid_image",
                "message": "Custom title",
                "hint": "Custom hint",
                "hint_key": "err.k.invalid_image.hintSize",
                "extensions": { "kind": "ignored", "customField": 7 }
            }),
        )
        .unwrap();
        let env = custom["envelope"].as_object().unwrap();
        assert_eq!(env["kind"], "invalid_image");
        assert!(!env.contains_key("titleKey"));
        assert_eq!(env["hintKey"], "err.k.invalid_image.hintSize");
        assert_eq!(env["customField"], 7);

        // Unknown kind downgrades to generic and flags unknown_kind.
        let unknown = dispatch(
            &mut state,
            "ee_make_envelope",
            &json!({ "kind": "rateLimit" }),
        )
        .unwrap();
        assert!(unknown["unknown_kind"].as_bool().unwrap());
        assert_eq!(unknown["envelope"]["kind"], "generic");
        assert_eq!(unknown["envelope"]["titleKey"], "err.k.generic.title");

        // Unicode-safe 300-char slicing.
        let long_cn = "中".repeat(350);
        let sliced = dispatch(
            &mut state,
            "ee_make_envelope",
            &json!({ "kind": "generic", "detail": long_cn, "raw": long_cn }),
        )
        .unwrap();
        assert_eq!(
            sliced["envelope"]["detail"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            300
        );
        assert_eq!(
            sliced["envelope"]["raw"].as_str().unwrap().chars().count(),
            300
        );
    }

    #[test]
    fn classify_precedence_and_heuristics() {
        let mut state = RpcState::new();

        // Programming builtins outrank incidental provider text.
        let r = dispatch(
            &mut state,
            "ee_classify_exception",
            &json!({
                "exc": {
                    "type_name": "ValueError",
                    "mro_names": ["ValueError", "Exception", "BaseException", "object"],
                    "mro_qualnames": ["builtins.ValueError", "builtins.Exception"],
                    "message": "HTTP 429 too many requests"
                }
            }),
        )
        .unwrap();
        assert_eq!(r, "internal");

        // TimeoutError outranks incidental 429 text.
        let r = dispatch(
            &mut state,
            "ee_classify_exception",
            &json!({
                "exc": {
                    "type_name": "TranslationDeadlineExhausted",
                    "mro_names": ["TranslationDeadlineExhausted", "TimeoutError"],
                    "mro_qualnames": ["lib.translate.errors.TranslationDeadlineExhausted", "builtins.TimeoutError"],
                    "message": "dispatch error: API HTTP 429: too many requests"
                }
            }),
        )
        .unwrap();
        assert_eq!(r, "timeout");

        // Strong quota markers outrank HTTP 429/403 heuristics.
        let r = dispatch(
            &mut state,
            "ee_classify_exception",
            &json!({
                "exc": {
                    "type_name": "RuntimeError",
                    "mro_names": ["RuntimeError"],
                    "mro_qualnames": ["builtins.RuntimeError"],
                    "message": "API HTTP 429: {\"error\":{\"code\":\"insufficient_quota\"}}"
                }
            }),
        )
        .unwrap();
        assert_eq!(r, "quota");

        // OAuth reauth phrases.
        let r = dispatch(
            &mut state,
            "ee_classify_exception",
            &json!({
                "exc": {
                    "type_name": "RuntimeError",
                    "mro_names": ["RuntimeError"],
                    "mro_qualnames": ["builtins.RuntimeError"],
                    "message": "Codex subscription not logged in (no valid OAuth token)"
                }
            }),
        )
        .unwrap();
        assert_eq!(r, "oauth_reauth");

        // StorageError codes.
        let r = dispatch(
            &mut state,
            "ee_classify_exception",
            &json!({
                "exc": {
                    "type_name": "StorageError",
                    "mro_names": ["StorageError", "RuntimeError"],
                    "mro_qualnames": ["lib.storage_contracts.errors.StorageError", "builtins.RuntimeError"],
                    "message": "storage unavailable",
                    "code": "database_unavailable"
                }
            }),
        )
        .unwrap();
        assert_eq!(r, "storage_unavailable");

        // Host thread refusal.
        let refusal = dispatch(
            &mut state,
            "ee_is_host_thread_refusal",
            &json!({
                "exc": {
                    "type_name": "RuntimeError",
                    "mro_names": ["RuntimeError"],
                    "mro_qualnames": ["builtins.RuntimeError"],
                    "message": "can't start new thread"
                }
            }),
        )
        .unwrap();
        assert!(refusal.as_bool().unwrap());
    }

    #[test]
    fn from_exception_special_branches() {
        let mut state = RpcState::new();

        // Local PromptTooLongError scrubs secret raw text and preserves token counts.
        let res = dispatch(
            &mut state,
            "ee_from_exception",
            &json!({
                "exc": {
                    "type_name": "PromptTooLongError",
                    "mro_names": ["PromptTooLongError", "Exception"],
                    "mro_qualnames": ["lib.llm.llm_errors.PromptTooLongError"],
                    "message": "SECRET-PROMPT-BODY",
                    "origin": "local",
                    "reason": "tool_schema_floor",
                    "tool_schema_tokens": 13833,
                    "prompt_budget_tokens": 1,
                    "total_tokens": 29030,
                    "context_window_tokens": 128000
                },
                "model": "synthetic-model",
                "context": "task-fatal",
                "source": "orchestrator"
            }),
        )
        .unwrap();
        let env = &res["envelope"];
        assert_eq!(env["kind"], "prompt_too_long");
        assert_eq!(env["origin"], "local");
        assert!(!env["providerReached"].as_bool().unwrap());
        assert!(!env["retryable"].as_bool().unwrap());
        assert_eq!(env["source"], "prompt-admission");
        assert_eq!(env["toolSchemaTokens"], 13833);
        assert!(!env["raw"].as_str().unwrap().contains("SECRET-PROMPT-BODY"));
        assert!(env["detail"]
            .as_str()
            .unwrap()
            .contains("toolSchemaTokens=13833"));
        assert!(env.get("titleKey").is_none());
        assert!(env.get("hintKey").is_none());

        // Degraded StorageError carries retryable=false.
        let res = dispatch(
            &mut state,
            "ee_from_exception",
            &json!({
                "exc": {
                    "type_name": "StorageError",
                    "mro_names": ["StorageError", "RuntimeError"],
                    "mro_qualnames": ["lib.storage_contracts.errors.StorageError", "builtins.RuntimeError"],
                    "message": "degraded",
                    "code": "database_unavailable",
                    "retryable": false
                }
            }),
        )
        .unwrap();
        assert_eq!(res["envelope"]["kind"], "storage_unavailable");
        assert!(!res["envelope"]["retryable"].as_bool().unwrap());

        // Billing stop preserves both statusCode and billingStop.
        let res = dispatch(
            &mut state,
            "ee_from_exception",
            &json!({
                "exc": {
                    "type_name": "RateLimitError",
                    "mro_names": ["RateLimitError", "Exception"],
                    "mro_qualnames": ["lib.llm.llm_errors.RateLimitError"],
                    "message": "API HTTP 402: credit exhausted",
                    "is_quota": true,
                    "status_code": 402,
                    "billing_stop": {
                        "providerId": "sankuai",
                        "statusCode": 402,
                        "scope": "key"
                    }
                }
            }),
        )
        .unwrap();
        assert_eq!(res["envelope"]["kind"], "quota");
        assert_eq!(res["envelope"]["statusCode"], 402);
        assert_eq!(res["envelope"]["billingStop"]["providerId"], "sankuai");
    }

    #[test]
    fn normalize_serde_schema_and_causes() {
        let mut state = RpcState::new();

        // Passthrough vs require_complete.
        let incomplete = json!({ "kind": "worker_lost", "message": "worker stopped" });
        let r1 = dispatch(
            &mut state,
            "ee_normalize_envelope",
            &json!({
                "value_type": "dict",
                "dict_value": incomplete,
                "require_complete": false
            }),
        )
        .unwrap();
        assert!(r1["passthrough"].as_bool().unwrap());

        let r2 = dispatch(
            &mut state,
            "ee_normalize_envelope",
            &json!({
                "value_type": "dict",
                "dict_value": incomplete,
                "context": "durable recovery",
                "source": "orchestration:test",
                "require_complete": true
            }),
        )
        .unwrap();
        assert!(!r2["passthrough"].as_bool().unwrap());
        assert_eq!(r2["envelope"]["context"], "durable recovery");
        assert_eq!(r2["envelope"]["source"], "orchestration:test");

        // Roundtrip to_json / from_json.
        let sample = dispatch(
            &mut state,
            "ee_make_envelope",
            &json!({ "kind": "timeout" }),
        )
        .unwrap()["envelope"]
            .clone();
        let encoded = dispatch(
            &mut state,
            "ee_to_json",
            &json!({ "value_type": "dict", "value": sample }),
        )
        .unwrap();
        let decoded = dispatch(
            &mut state,
            "ee_from_json",
            &json!({ "text": encoded.as_str().unwrap() }),
        )
        .unwrap();
        assert_eq!(decoded["envelope"], sample);

        // Legacy plain string from_json.
        let legacy = dispatch(
            &mut state,
            "ee_from_json",
            &json!({ "text": "legacy plain error" }),
        )
        .unwrap();
        assert_eq!(legacy["envelope"]["kind"], "generic");
        assert_eq!(legacy["envelope"]["detail"], "legacy plain error");

        // Schema contract check.
        let schema = dispatch(&mut state, "ee_schema", &json!({})).unwrap();
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["required"].as_array().unwrap().len(), 10);
        assert_eq!(
            schema["properties"]["kind"]["enum"]
                .as_array()
                .unwrap()
                .len(),
            40
        );
        assert_eq!(
            schema["properties"]["billingStop"]["properties"]["keyTail"]["maxLength"],
            4
        );
        assert_eq!(
            schema["properties"]["totalTokens"]["maximum"],
            9_007_199_254_740_991_i64
        );

        // Task start failure cause clipping & storage classification.
        let cause = dispatch(
            &mut state,
            "ee_task_start_failure_cause",
            &json!({
                "type_name": "StorageError",
                "message": "storage.v2 peer closed mid-frame",
                "code": "database_protocol_error"
            }),
        )
        .unwrap();
        assert!(cause["detail"].as_str().unwrap().contains("mid-response"));
        assert!(cause["hint"].as_str().unwrap().contains("存储"));

        let long_cause = dispatch(
            &mut state,
            "ee_task_start_failure_cause",
            &json!({
                "type_name": "RuntimeError",
                "message": "x".repeat(500)
            }),
        )
        .unwrap();
        assert_eq!(long_cause["detail"].as_str().unwrap().chars().count(), 140);
        assert!(long_cause["hint"].is_null());

        // BadRequest envelope.
        let br = dispatch(
            &mut state,
            "ee_bad_request_envelope",
            &json!({ "detail": "missing model", "field": "model" }),
        )
        .unwrap();
        assert_eq!(
            br,
            json!({ "kind": "bad_request", "detail": "missing model", "field": "model" })
        );

        // is_envelope / is_complete_envelope checks.
        assert!(
            dispatch(&mut state, "ee_is_envelope", &json!({ "envelope": sample }))
                .unwrap()
                .as_bool()
                .unwrap()
        );
        assert!(dispatch(
            &mut state,
            "ee_is_complete_envelope",
            &json!({ "envelope": sample })
        )
        .unwrap()
        .as_bool()
        .unwrap());
        assert!(!dispatch(
            &mut state,
            "ee_is_complete_envelope",
            &json!({ "envelope": incomplete })
        )
        .unwrap()
        .as_bool()
        .unwrap());

        // Unknown op returns error.
        assert!(dispatch(&mut state, "ee_nonexistent", &json!({})).is_err());
    }
}
